//! Ferrobase CLI.
//!
//! Flags intentionally mirror PocketBase where they still make sense:
//! `serve --http=... --origins=...`, the global `--dev`, `--queryTimeout`,
//! `--publicDir`, `--indexFallback` and `--automigrate`, plus `superuser ...`
//! and `migrate ...`. Global flags are accepted both before and after the
//! subcommand like PocketBase's persistent flags.
//!
//! JavaScript hooks are intentionally unsupported: `--hooksDir` is rejected
//! with an explicit message, while `--hooksPool`/`--hooksWatch` are accepted
//! for command-line compatibility and warned about. `--https` terminates TLS
//! in-process: ACME (HTTP-01) for DNS domains and a cached self-signed
//! certificate for IP/localhost listeners. See [`tls`].

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use clap::{ArgAction, Args, CommandFactory, Parser, Subcommand};
use ferrobase_core::{App, Config, parse_http_addr};

mod logging;
mod migrate;
mod migrations;
mod migrations_startup;
mod tls;

#[derive(Debug, Parser)]
#[command(
    name = "ferrobase",
    // Clap prints `<name> <version>`; PocketBase (cobra) prints
    // `<name> version <version>`, so fold the word into the version metadata
    // and disable the built-in `-V/--version` flag in favour of `-v/--version`.
    version = concat!("version ", env!("CARGO_PKG_VERSION")),
    disable_version_flag = true,
    about = "Ferrobase — the iron box for your data (PocketBase-compatible BaaS in Rust)"
)]
struct Cli {
    /// Print version information and exit (PocketBase's `-v`/`--version`).
    #[arg(short = 'v', long = "version", action = ArgAction::Version)]
    _version: (),

    /// PocketBase ignores the unknown `-V` flag and prints the root help; do
    /// the same so the observable output and exit code match.
    #[arg(short = 'V', action = ArgAction::Help, hide = true)]
    _upper_version: (),

    /// Data directory (PocketBase-compatible).
    ///
    /// Defaults to `pb_data` next to the executable (`argv[0]`'s directory),
    /// exactly like PocketBase. An explicit value is relative to the current
    /// working directory.
    #[arg(long, global = true, value_name = "DIR")]
    dir: Option<PathBuf>,

    /// Name of the environment variable whose 16, 24 or 32 character value is
    /// used as the AES-GCM key for the stored settings (PocketBase-compatible).
    #[arg(long = "encryptionEnv", global = true, value_name = "ENV")]
    encryption_env: Option<String>,

    /// Directory with user-defined migrations (PocketBase-compatible flag).
    ///
    /// Ferrobase has no JavaScript migration loader, so `.js`/`.ts` files in
    /// this directory (or in the default `<dataDir>/../pb_migrations`) are
    /// rejected instead of being silently skipped. Empty directories and
    /// non-JavaScript files such as Ferrobase's own `.rs` stubs are accepted,
    /// matching PocketBase, which ignores everything except `.js`/`.ts`.
    #[arg(long = "migrationsDir", global = true, value_name = "DIR")]
    migrations_dir: Option<PathBuf>,

    /// Development mode (verbose logs, relaxed UI caching).
    #[arg(
        long,
        global = true,
        num_args = 0..=1,
        require_equals = true,
        default_missing_value = "true",
        default_value_t = false,
        action = ArgAction::Set
    )]
    dev: bool,

    /// Default SELECT query timeout in seconds (PocketBase-compatible).
    ///
    /// Go's flag is a plain `int`; `0` and negative values are normalized to
    /// `core.DefaultQueryTimeout` (30s) when the app config is built.
    #[arg(
        long = "queryTimeout",
        global = true,
        default_value_t = 30,
        value_name = "SECONDS",
        allow_hyphen_values = true
    )]
    query_timeout: i64,

    /// Write a migration file whenever a collection is created, updated or
    /// deleted (PocketBase's `plugins/migratecmd` automigrate).
    ///
    /// Enabled by default like PocketBase. The snapshots are written in
    /// Ferrobase's compiled Rust migration form into `--migrationsDir`
    /// (`<dataDir>/../pb_migrations` when unset) and recorded in `_migrations`,
    /// so a replay through `migrate up` does not apply them twice.
    #[arg(
        long,
        global = true,
        num_args = 0..=1,
        require_equals = true,
        default_missing_value = "true",
        default_value_t = true,
        action = ArgAction::Set
    )]
    automigrate: bool,

    /// Report the automigration that a collection change would write, without
    /// writing the file or recording the `_migrations` row.
    #[arg(
        long = "automigrateDryRun",
        global = true,
        num_args = 0..=1,
        require_equals = true,
        default_missing_value = "true",
        default_value_t = false,
        action = ArgAction::Set
    )]
    automigrate_dry_run: bool,

    /// Directory to serve static files from (defaults to `pb_public` next to the
    /// executable, like PocketBase).
    #[arg(long = "publicDir", global = true, value_name = "DIR")]
    public_dir: Option<PathBuf>,

    /// Fall back to `index.html` on a missing static path (SPA routes).
    #[arg(
        long = "indexFallback",
        global = true,
        num_args = 0..=1,
        require_equals = true,
        default_missing_value = "true",
        default_value_t = true,
        action = ArgAction::Set
    )]
    index_fallback: bool,

    /// Rejected: Ferrobase has no JavaScript hooks. Use Rust plugins instead.
    #[arg(long = "hooksDir", global = true, value_name = "DIR")]
    hooks_dir: Option<PathBuf>,

    /// Accepted for compatibility but ignored: Ferrobase has no JS hooks.
    #[arg(long = "hooksPool", global = true, value_name = "N")]
    hooks_pool: Option<u32>,

    /// Accepted for compatibility but ignored: Ferrobase has no JS hooks.
    #[arg(
        long = "hooksWatch",
        global = true,
        num_args = 0..=1,
        require_equals = true,
        default_missing_value = "true",
        action = ArgAction::Set
    )]
    hooks_watch: Option<bool>,

    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Starts the HTTP server (default command when a subcommand is given).
    Serve(ServeArgs),
    /// Manage superusers.
    Superuser(SuperuserArgs),
    /// Manage the migration history (`up`, `down`, `history`, `create`).
    Migrate(migrate::MigrateArgs),
    /// Not supported: Ferrobase has no online self-update channel.
    Update(UpdateArgs),
    /// Captures an unknown command so it can be reported with PocketBase's
    /// wording and exit code 1 instead of clap's default exit code 2.
    #[command(external_subcommand)]
    External(Vec<String>),
}

#[derive(Debug, Args)]
struct UpdateArgs {
    /// Accepted for PocketBase compatibility (Ferrobase never updates itself).
    #[arg(
        long = "backup",
        num_args = 0..=1,
        require_equals = true,
        default_missing_value = "true",
        default_value_t = true,
        action = ArgAction::Set
    )]
    _backup: bool,
}

#[derive(Debug, Args)]
struct SuperuserArgs {
    #[command(subcommand)]
    action: Option<SuperuserAction>,
}

#[derive(Debug, Subcommand)]
enum SuperuserAction {
    /// Creates a superuser.
    Create { email: String, password: String },
    /// Changes an existing superuser's password.
    Update { email: String, password: String },
    /// Creates the superuser, or updates the password when the email exists.
    Upsert { email: String, password: String },
    /// Deletes a superuser by email.
    Delete { email: String },
    /// Creates a new one-time password (OTP) for a superuser.
    Otp {
        /// Superuser email. Missing or invalid input is rejected like PocketBase.
        email: Option<String>,
    },
    /// Updates the superuser IPs whitelist setting.
    ///
    /// The IP/subnet arguments must be space separated; leave empty to clear the
    /// whitelist restriction.
    Ips {
        /// IPs or CIDR subnets. Values are stored verbatim, like PocketBase.
        #[arg(value_name = "IP/CIDR")]
        ips: Vec<String>,
    },
}

#[derive(Debug, Args)]
struct ServeArgs {
    /// HTTP listen address, e.g. 127.0.0.1:8090 or :8090.
    ///
    /// Defaults to `127.0.0.1:8090`, or `0.0.0.0:80` when domain arguments are
    /// given (PocketBase's `serve [domain(s)]` behavior).
    #[arg(long, value_name = "ADDR")]
    http: Option<String>,

    /// TLS listen address, e.g. 127.0.0.1:8443.
    ///
    /// DNS domains use ACME (HTTP-01) and IP/localhost hosts use a cached,
    /// self-signed certificate; both are stored in `<dir>/.autocert_cache`.
    /// Incoming HTTP traffic is redirected to HTTPS, like PocketBase.
    #[arg(long, value_name = "ADDR")]
    https: Option<String>,

    /// Comma-separated CORS allowed origins (default `*`).
    #[arg(
        long,
        value_delimiter = ',',
        default_value = "*",
        value_name = "ORIGINS"
    )]
    origins: Vec<String>,

    /// Optional certificate domain(s) for ACME/HTTPS (PocketBase-compatible).
    ///
    /// Domain arguments default the HTTP listener to `0.0.0.0:80` and enable
    /// HTTPS (also `0.0.0.0:443` by default) with an ACME certificate.
    #[arg(value_name = "DOMAIN")]
    domains: Vec<String>,
}

impl ServeArgs {
    #[cfg(test)]
    fn defaults() -> Self {
        Self {
            http: None,
            https: None,
            origins: vec!["*".to_owned()],
            domains: Vec::new(),
        }
    }
}

/// Global flags shared by every subcommand.
#[derive(Debug, Clone)]
struct GlobalOptions {
    dir: PathBuf,
    encryption_env: Option<String>,
    dev: bool,
    query_timeout: Duration,
    automigrate: bool,
    automigrate_dry_run: bool,
    public_dir: Option<PathBuf>,
    index_fallback: bool,
    hooks_dir: Option<PathBuf>,
    hooks_pool: Option<u32>,
    hooks_watch: Option<bool>,
    migrations_dir: Option<PathBuf>,
}

impl Cli {
    fn global_options(&self) -> GlobalOptions {
        GlobalOptions {
            dir: self
                .dir
                .clone()
                .unwrap_or_else(ferrobase_core::default_data_dir),
            encryption_env: self.encryption_env.clone(),
            dev: self.dev,
            // Go's `BaseAppConfig` replaces `<= 0` with
            // `core.DefaultQueryTimeout` (30s).
            query_timeout: if self.query_timeout <= 0 {
                ferrobase_core::config::DEFAULT_QUERY_TIMEOUT
            } else {
                Duration::from_secs(self.query_timeout.unsigned_abs())
            },
            automigrate: self.automigrate,
            automigrate_dry_run: self.automigrate_dry_run,
            public_dir: self.public_dir.clone(),
            index_fallback: self.index_fallback,
            hooks_dir: self.hooks_dir.clone(),
            hooks_pool: self.hooks_pool,
            hooks_watch: self.hooks_watch,
            migrations_dir: self.migrations_dir.clone(),
        }
    }
}

impl GlobalOptions {
    /// Runtime config shared by commands that bootstrap an [`App`].
    fn base_config(&self, addr: SocketAddr) -> Config {
        let mut config = Config::new(&self.dir, addr, self.dev);
        if let Some(env_name) = &self.encryption_env {
            config = config.with_encryption_env(env_name);
        }
        if let Some(public_dir) = &self.public_dir {
            config = config.with_public_dir(public_dir);
        }
        config
            .with_index_fallback(self.index_fallback)
            .with_query_timeout(self.query_timeout)
            .with_backup_max_download_bytes_from_env()
    }

    fn serve_config(&self, addr: SocketAddr, args: &ServeArgs) -> Config {
        self.base_config(addr)
            .with_allowed_origins(normalize_origins(&args.origins))
    }
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let cli = Cli::parse();
    let flags = cli.global_options();

    // PocketBase prints the root help and exits 0 on a bare invocation; it
    // does not start the server implicitly.
    let Some(command) = cli.command else {
        print_help_for(None)?;
        return Ok(());
    };

    match command {
        Command::Serve(args) => serve(args, flags).await,
        Command::Superuser(args) => superuser(args, &flags).await,
        Command::Migrate(args) => migrate::run(flags.dir, flags.migrations_dir.clone(), args).await,
        Command::Update(_) => {
            anyhow::bail!(
                "the `update` command is not supported: Ferrobase is distributed as a plain \
                 binary and has no online self-update channel; download the new release and \
                 replace the executable (data directories and `--dir` are preserved)"
            )
        }
        Command::External(args) => {
            // PocketBase (cobra) reports unknown commands on stderr with exit
            // code 1; clap would exit 2 with usage text. Match Go's observable
            // behavior instead.
            let name = args.first().map(String::as_str).unwrap_or_default();
            eprintln!("unknown command {name:?} for {:?}", app_name());
            std::process::exit(1);
        }
    }
}

/// The executable name PocketBase uses in user-facing messages
/// (`filepath.Base(os.Args[0])`).
fn app_name() -> String {
    std::env::args_os()
        .next()
        .and_then(|arg| {
            std::path::Path::new(&arg)
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
        })
        .unwrap_or_else(|| "ferrobase".to_owned())
}

/// Prints the root help, or one subcommand's help when `name` is given.
fn print_help_for(name: Option<&str>) -> anyhow::Result<()> {
    let mut command = Cli::command();
    match name {
        Some(name) => {
            if let Some(subcommand) = command.find_subcommand_mut(name) {
                subcommand.print_help()?;
            } else {
                command.print_help()?;
            }
        }
        None => command.print_help()?,
    }
    println!();
    Ok(())
}

/// A resolved `serve` invocation: config, domain arguments and TLS listener.
#[derive(Debug)]
struct ServeSetup {
    config: Config,
    domains: Vec<String>,
    https_addr: Option<SocketAddr>,
}

/// Resolves `serve`'s listener/config.
///
/// This is kept free of I/O so flag behavior is unit-testable. Listener
/// defaults match PocketBase's `cmd/serve.go`:
///
/// * no domain args: HTTP `127.0.0.1:8090`, no TLS unless `--https` is set;
/// * domain args: HTTP `0.0.0.0:80` and HTTPS `0.0.0.0:443`;
/// * an explicit non-empty `--http`/`--https` always wins, and `--https ""`
///   disables TLS only when no domain args are present (Go fills the HTTPS
///   default back in for the domain form).
fn resolve_serve(flags: &GlobalOptions, args: &ServeArgs) -> anyhow::Result<ServeSetup> {
    if let Some(hooks_dir) = &flags.hooks_dir
        && !hooks_dir.as_os_str().is_empty()
    {
        anyhow::bail!(
            "--hooksDir={} is not supported: Ferrobase has no JavaScript hooks; \
             compile a Rust Plugin into the binary instead",
            hooks_dir.display()
        );
    }

    let domains = normalize_domains(&args.domains);
    let http = args
        .http
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| {
            if domains.is_empty() {
                "127.0.0.1:8090".to_owned()
            } else {
                "0.0.0.0:80".to_owned()
            }
        });
    let addr = parse_http_addr(&http)?;
    let https_addr = resolve_https_addr(args.https.as_deref(), &domains)?;

    Ok(ServeSetup {
        config: flags.serve_config(addr, args),
        domains,
        https_addr,
    })
}

/// Applies PocketBase's `--https`/domain defaults.
fn resolve_https_addr(
    value: Option<&str>,
    domains: &[String],
) -> anyhow::Result<Option<SocketAddr>> {
    match value.map(str::trim) {
        Some("") | None => {
            if domains.is_empty() {
                Ok(None)
            } else {
                Ok(Some(parse_http_addr("0.0.0.0:443")?))
            }
        }
        Some(value) => Ok(Some(parse_http_addr(value)?)),
    }
}

/// Trims entries, splits comma-separated values and restores the `*` default.
fn normalize_origins(origins: &[String]) -> Vec<String> {
    let origins: Vec<String> = origins
        .iter()
        .flat_map(|origin| origin.split(','))
        .map(str::trim)
        .filter(|origin| !origin.is_empty())
        .map(str::to_owned)
        .collect();
    if origins.is_empty() {
        vec!["*".to_owned()]
    } else {
        origins
    }
}

/// Accepts `serve example.com example.com:443` and the comma-separated form.
fn normalize_domains(domains: &[String]) -> Vec<String> {
    domains
        .iter()
        .flat_map(|domain| domain.split(','))
        .map(str::trim)
        .filter(|domain| !domain.is_empty())
        .map(str::to_owned)
        .collect()
}

async fn serve(args: ServeArgs, flags: GlobalOptions) -> anyhow::Result<()> {
    let ServeSetup {
        config,
        domains,
        https_addr,
    } = resolve_serve(&flags, &args)?;
    // Refuse to boot when the deployment still relies on PocketBase JS
    // migrations: booting silently would serve a schema that was never applied.
    migrate::reject_user_js_migrations(&config.data_dir, flags.migrations_dir.as_deref())?;
    init_tracing(flags.dev);
    warn_ignored_hooks(&flags);

    let http_addr = config.http_addr;
    let data_dir = config.data_dir.clone();
    let tls_plan = https_addr
        .map(|https_addr| tls::plan(https_addr, http_addr, &domains))
        .transpose()?;

    let mut app = App::new(config);
    // PocketBase's bundled `migratecmd` plugin binds the automigrate hooks to
    // the collection create/update/delete request events before the server
    // starts; Ferrobase mirrors that when `--automigrate` is on (default).
    // `--automigrateDryRun` keeps the hooks computing the snapshot but writes
    // neither the file nor the history row.
    let automigrate_dir = flags
        .migrations_dir
        .clone()
        .unwrap_or_else(|| migrate::default_migrations_dir(&data_dir));
    let automigrate =
        migrate::Automigrate::new(automigrate_dir).with_dry_run(flags.automigrate_dry_run);
    if flags.automigrate {
        tracing::debug!(
            dir = %automigrate.dir().display(),
            dry_run = automigrate.is_dry_run(),
            "automigrate enabled for collection create/update/delete"
        );
        automigrate.install(&mut app);
    } else {
        tracing::debug!("automigrate disabled (--automigrate=false)");
    }

    app.bootstrap().await?;
    // The `Arc` is needed before the migration step: an app-aware migration
    // receives the transaction-bound app (and its self handle) as `Arc<App>`,
    // exactly like PocketBase handing `txApp` to `m.Register`'s closure.
    let app = Arc::new(app);
    app.install_self_handle(&app);
    // PocketBase applies the pending app migrations at the top of
    // `apis.Serve`, after bootstrap and before the router/listener. A failure
    // exits before the port is bound, so a half-migrated schema is never
    // served.
    migrations_startup::apply_on_start(
        &app,
        &migrations::system_migrations(),
        &migrations::app_migrations(),
    )
    .await?;
    // PocketBase starts its cron ticker on `OnServe`; bootstrapping only
    // registers the default jobs.
    app.start_cron()?;
    // `apis.loadInstaller` runs after the listener is up and creates the
    // placeholder superuser when no real superuser exists yet. It is a
    // best-effort step there (failures only log a warning), so keep `serve`
    // alive even when the insert fails. The returned flag is the installer
    // state reported to `OnServe`.
    let installer = match ensure_installer_superuser(app.db()).await {
        Ok(installer) => installer,
        Err(error) => {
            tracing::warn!(%error, "failed to initialize installer superuser");
            false
        }
    };

    // Automatic backups (`__pbAutoBackup__`) report through `on_backup_create`
    // exactly like manual `POST /api/backups` calls; the bridge needs the `Arc`
    // before it can spawn (it holds only a weak app reference). Start it before
    // the server so a job that fires on the first cron tick is observed.
    app.start_backup_hook_bridge();
    // PocketBase starts its `.notify` watcher from `OnBootstrap`; Ferrobase
    // needs the `Arc` first because the reload task only holds a weak app
    // reference. A watcher failure is non-fatal, exactly like Go (it logs a
    // warning and keeps serving).
    if let Err(error) = app.start_notify_watcher() {
        tracing::warn!(%error, "Notify dir watcher failure.");
    }

    // `ServerBuilder` owns the plain HTTP lifecycle: bind -> OnServe -> freeze
    // -> serve -> flush request logs -> terminate. The HTTPS path keeps its
    // TLS listener, redirects and ACME plumbing in `serve_tls` and only reuses
    // the builder's router composition (`build_with_request_log`), so its
    // behavior is unchanged.
    let mut builder = ferrobase_api::server::ServerBuilder::new(Arc::clone(&app));
    builder.installer(installer);
    match tls_plan {
        None => {
            builder.bind_addr(http_addr);
            builder.serve().await?;
            Ok(())
        }
        Some(plan) => {
            // The HTTPS path now uses the same prepare/OnServe/freeze order as
            // plain HTTP. The caller owns the bound listener because TLS
            // termination happens after `prepare_with_listener`.
            let (tls_meta, certificate) = match &plan.certificate {
                tls::CertificatePlan::Local { hosts } => {
                    let certificate = tls::ensure_local_certificate(&data_dir, hosts)?;
                    (
                        ferrobase_api::server::ServeTls::Local {
                            cert_path: certificate.cert_path.clone(),
                            key_path: certificate.key_path.clone(),
                        },
                        Some(certificate),
                    )
                }
                tls::CertificatePlan::Acme { domains } => (
                    ferrobase_api::server::ServeTls::Acme {
                        domains: domains.clone(),
                    },
                    None,
                ),
            };
            builder.tls(tls_meta);
            let listener = std::net::TcpListener::bind(plan.https_addr).map_err(|error| {
                anyhow::anyhow!("failed to listen on https {}: {error}", plan.https_addr)
            })?;
            listener.set_nonblocking(true)?;
            let (router, request_log, listener) = builder.prepare_with_listener(listener).await?;
            let result = serve_tls(plan, certificate, &data_dir, router, listener).await;
            teardown(&app, &request_log).await;
            result
        }
    }
}

/// Runs the selected listener and always tears the app down afterwards.
///
/// The plain HTTP path now uses `ServerBuilder::serve`, which owns the same
/// teardown (request-log flush -> `terminate` -> `clear_bootstrap`). This
/// wrapper remains the HTTPS exit path (and is still exercised directly by the
/// teardown regression test): the listener result is captured (never `?`) and
/// [`teardown`] runs before it is returned, so a bind failure still fires the
/// lifecycle hooks. Request logs are flushed before the app teardown, matching
/// PocketBase's `OnBootstrapClear` -> `ClearBootstrap` order.
#[cfg(test)]
async fn run_until_shutdown(
    app: &App,
    request_log: &ferrobase_api::request_log::RequestLogState,
    http_addr: SocketAddr,
    data_dir: &std::path::Path,
    router: axum::Router,
) -> anyhow::Result<()> {
    let _ = data_dir;
    let result = serve_http(http_addr, router).await;

    teardown(app, request_log).await;
    result
}

/// Runs the plain HTTP listener until a shutdown signal or a server error.
#[cfg(test)]
async fn serve_http(http_addr: SocketAddr, router: axum::Router) -> anyhow::Result<()> {
    let listener = tokio::net::TcpListener::bind(http_addr).await?;
    let local_addr = listener.local_addr()?;
    tracing::info!(address = %local_addr, "Server started");

    // Expose the peer address so request logs can record `remoteIP`
    // like PocketBase does, plus the per-connection abort handle the
    // realtime transport boundary needs (Go's unread-body RST).
    axum::serve(listener, ferrobase_api::abort_aware_make_service(router))
        .with_graceful_shutdown(shutdown_signal())
        .await?;
    Ok(())
}

/// The one shutdown path shared by the HTTP and HTTPS servers.
///
/// Order matters and mirrors PocketBase's `OnBootstrapClear` handler:
///
/// 1. flush the request-log batch writer (cannot live in core because the API
///    crate owns it),
/// 2. `App::terminate`, which stops the notify watcher and cron, fires
///    `on_terminate`, removes the notify markers and closes the databases,
/// 3. `App::clear_bootstrap` (already done by `terminate`; idempotent, called
///    explicitly so the `Terminate` -> `BootstrapClear` order stays visible).
///
/// This works through `&App`, so another live `Arc<App>` holder (the router or
/// the log writer) can no longer suppress the hooks the way `Arc::try_unwrap`
/// did.
async fn teardown(app: &App, request_log: &ferrobase_api::request_log::RequestLogState) {
    request_log.shutdown().await;
    app.terminate().await;
    app.clear_bootstrap().await;
}

/// Starts the HTTPS listener plus PocketBase's plain HTTP redirect listener.
///
/// Go ignores errors from the redirect listener (it is started with
/// `go http.ListenAndServe(...)`), so a busy `--http` port must not stop the
/// HTTPS server; we log a warning instead. The HTTPS listener itself is bound
/// before the banner is logged, so a busy port fails the command like Go's
/// `net.Listen` error path.
async fn serve_tls(
    plan: tls::TlsPlan,
    certificate: Option<tls::LocalCertificate>,
    data_dir: &std::path::Path,
    router: axum::Router,
    listener: std::net::TcpListener,
) -> anyhow::Result<()> {
    tls::install_crypto_provider();

    let router = tls::with_www_redirects(router, plan.www_redirects.clone());
    let make_service = router.into_make_service_with_connect_info::<SocketAddr>();
    let bound_addr = listener.local_addr()?;

    match &plan.certificate {
        tls::CertificatePlan::Local { hosts } => {
            let certificate = match certificate {
                Some(certificate) => certificate,
                None => tls::ensure_local_certificate(data_dir, hosts)?,
            };
            let config = tls::local_server_config(&certificate)?;
            tracing::info!(
                address = %plan.base_url,
                https_address = %bound_addr,
                http_address = %plan.http_addr,
                certificate = plan.certificate.label(),
                certificate_file = %certificate.cert_path.display(),
                generated = certificate.generated,
                "Server started"
            );

            let http_task = spawn_http_redirect(
                plan.http_addr,
                tls::redirect_router(plan.allowed_hosts.clone(), None),
            );
            // `abort_aware_acceptor` captures the accepted socket before the
            // TLS handshake so `/api/realtime` can abort the connection with
            // Go's post-handler body semantics (see `ferrobase_api::connection`).
            let tls_acceptor = axum_server::tls_rustls::RustlsAcceptor::new(
                axum_server::tls_rustls::RustlsConfig::from_config(config),
            );
            let server = axum_server::from_tcp(listener)?
                .acceptor(ferrobase_api::abort_aware_acceptor(tls_acceptor))
                .serve(make_service);

            let result = tokio::select! {
                result = server => result,
                () = shutdown_signal() => {
                    tracing::info!("Shutdown signal received");
                    Ok(())
                }
            };
            http_task.abort();
            result?;
        }
        tls::CertificatePlan::Acme { domains } => {
            let (state, resolver, acceptor) = tls::acme_state(data_dir, domains)?;
            let acme_task =
                tls::spawn_acme_state(state, data_dir.join(tls::AUTOCERT_CACHE_DIR_NAME));
            tracing::info!(
                address = %plan.base_url,
                https_address = %bound_addr,
                http_address = %plan.http_addr,
                certificate = plan.certificate.label(),
                "Server started"
            );

            let http_task = spawn_http_redirect(
                plan.http_addr,
                tls::redirect_router(plan.allowed_hosts.clone(), Some(resolver)),
            );
            let server = axum_server::from_tcp(listener)?
                .acceptor(ferrobase_api::abort_aware_acceptor(acceptor))
                .serve(make_service);

            let result = tokio::select! {
                result = server => result,
                () = shutdown_signal() => {
                    tracing::info!("Shutdown signal received");
                    Ok(())
                }
            };
            http_task.abort();
            acme_task.abort();
            result?;
        }
    }
    Ok(())
}

/// Spawns the plain HTTP listener used in HTTPS mode.
fn spawn_http_redirect(addr: SocketAddr, router: axum::Router) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        match tokio::net::TcpListener::bind(addr).await {
            Ok(listener) => {
                let local_addr = listener.local_addr().unwrap_or(addr);
                tracing::info!(
                    address = %local_addr,
                    "HTTP->HTTPS redirect listener started"
                );
                if let Err(err) = axum::serve(listener, router).await {
                    tracing::warn!(error = %err, "HTTP->HTTPS redirect listener stopped");
                }
            }
            // PocketBase ignores this error as well (the goroutine result is
            // discarded); HTTPS keeps serving.
            Err(err) => tracing::warn!(
                address = %addr,
                error = %err,
                "failed to start the HTTP->HTTPS redirect listener"
            ),
        }
    })
}

/// JS hooks flags are accepted for command-line compatibility but warned about,
/// never silently ignored.
fn warn_ignored_hooks(flags: &GlobalOptions) {
    if flags.hooks_pool.is_some() {
        tracing::warn!(
            "--hooksPool is accepted for PocketBase compatibility but ignored: \
             Ferrobase has no JavaScript hooks"
        );
    }
    if flags.hooks_watch.is_some() {
        tracing::warn!(
            "--hooksWatch is accepted for PocketBase compatibility but ignored: \
             Ferrobase has no JavaScript hooks"
        );
    }
}

async fn superuser(args: SuperuserArgs, flags: &GlobalOptions) -> anyhow::Result<()> {
    let Some(action) = args.action else {
        // PocketBase prints the command help and exits 0 when no action is
        // given; it never silently starts the server or does nothing.
        print_help_for(Some("superuser"))?;
        return Ok(());
    };

    // Refuse to manage accounts in a data directory whose schema depends on
    // PocketBase JS migrations that Ferrobase cannot apply.
    migrate::reject_user_js_migrations(&flags.dir, flags.migrations_dir.as_deref())?;

    init_tracing(flags.dev);
    let addr: SocketAddr = parse_http_addr("127.0.0.1:0")?;
    let mut app = App::new(flags.base_config(addr));
    app.bootstrap().await?;
    let db = app.db();

    match action {
        SuperuserAction::Create { email, password } => {
            validate_superuser_email(&email)?;
            validate_superuser_password(&password, "failed to create new superuser account")?;
            if exists(db, &email).await? {
                anyhow::bail!(
                    "failed to create new superuser account: email: Value must be unique."
                );
            }
            insert_superuser(db, &email, &password).await?;
            println!("Successfully created new superuser {email:?}!");
        }
        SuperuserAction::Update { email, password } => {
            validate_superuser_email(&email)?;
            ensure_present(db, &email).await?;
            let context = format!("failed to change superuser {email:?} password");
            validate_superuser_password(&password, &context)?;
            update_password(db, &email, &password).await?;
            println!("Successfully changed superuser {email:?} password!");
        }
        SuperuserAction::Upsert { email, password } => {
            validate_superuser_email(&email)?;
            validate_superuser_password(&password, "failed to upsert superuser account")?;
            if exists(db, &email).await? {
                update_password(db, &email, &password).await?;
            } else {
                insert_superuser(db, &email, &password).await?;
            }
            println!("Successfully saved superuser {email:?}!");
        }
        SuperuserAction::Delete { email } => {
            validate_superuser_email_message(&email, "invalid or missing email address")?;
            if !exists(db, &email).await? {
                // Go logs this in yellow to stdout and still exits 0.
                println!("superuser {email:?} is missing or already deleted");
                app.shutdown();
                return Ok(());
            }
            if count_superusers(db).await? == 1 {
                anyhow::bail!(
                    "failed to delete superuser {email:?}: You can't delete the only existing superuser."
                );
            }
            delete_superuser(db, &email).await?;
            println!("Successfully deleted superuser {email:?}!");
        }
        SuperuserAction::Otp { email } => {
            create_superuser_otp(&app, email.as_deref().unwrap_or_default()).await?;
        }
        SuperuserAction::Ips { ips } => {
            update_superuser_ips(&app, &ips).await?;
        }
    }
    app.shutdown();
    Ok(())
}

/// PocketBase's `is.EmailFormat` check for `create`/`update`/`upsert`.
fn validate_superuser_email(email: &str) -> anyhow::Result<()> {
    validate_superuser_email_message(email, "missing or invalid email address")
}

/// PocketBase's `is.EmailFormat` check with a command-specific message.
///
/// `delete`/`otp` word it "invalid or missing email address" while
/// `create`/`update`/`upsert` use "missing or invalid email address".
fn validate_superuser_email_message(email: &str, message: &str) -> anyhow::Result<()> {
    if email.is_empty() || !ferrobase_core::settings_validate::is_email(email) {
        anyhow::bail!("{message}");
    }
    Ok(())
}

/// Validates a superuser password like the Go `password` field.
///
/// PocketBase counts Unicode code points (not bytes), requires at least 8 and
/// rejects more than 71 (the bcrypt input limit is 72 bytes). `context` is the
/// operation prefix used by Go's `App.Save` error wrapper.
fn validate_superuser_password(password: &str, context: &str) -> anyhow::Result<()> {
    let length = password.chars().count();
    if password.is_empty() {
        anyhow::bail!("{context}: password: cannot be blank.");
    }
    if length < 8 {
        anyhow::bail!("{context}: password: Must be at least 8 character(s).");
    }
    if length > 71 {
        anyhow::bail!("{context}: password: Must be less than 71 character(s).");
    }
    Ok(())
}

/// Updates `settings.superuserIPs` with the exact `ips` arguments (empty clears).
async fn update_superuser_ips(app: &App, ips: &[String]) -> anyhow::Result<()> {
    let mut settings = (*app.settings()).clone();
    settings.superuser_ips = ips.to_vec();
    // Format the error like Go's `validation.Errors.Error()`, which is what
    // `log.Fatal(App.Save(settings))` prints from `superuser ips`.
    if let Err(errors) = settings.validate() {
        anyhow::bail!(
            "{}",
            ferrobase_core::settings_validate::format_go_validation_errors(&errors)
        );
    }
    app.save_settings(settings).await?;

    if ips.is_empty() {
        println!("Successfully cleared SuperuserIPs setting!");
    } else {
        println!("Successfully updated SuperuserIPs setting:");
        for (index, ip) in ips.iter().enumerate() {
            if index + 1 == ips.len() {
                println!("└─ {ip}");
            } else {
                println!("├─ {ip}");
            }
        }
    }
    Ok(())
}

/// Creates an OTP for an existing `_superusers` record, mirroring
/// `superuserOTPCommand` in `cmd/superuser.go`.
///
/// The plain code is printed once; only its bcrypt hash is persisted in
/// `_otps`, exactly like PocketBase's OTP model.
async fn create_superuser_otp(app: &App, email: &str) -> anyhow::Result<()> {
    validate_superuser_email_message(email, "invalid or missing email address")?;

    let superuser_id = {
        let email = email.to_owned();
        app.db()
            .with_conn(move |conn| {
                use rusqlite::OptionalExtension as _;
                conn.query_row(
                    "SELECT id FROM `_superusers` WHERE email = ?1",
                    [&email],
                    |row| row.get::<_, String>(0),
                )
                .optional()
            })
            .await?
    };
    let Some(superuser_id) = superuser_id else {
        anyhow::bail!("superuser with email {email:?} doesn't exist");
    };

    let collection = app
        .collection("_superusers")
        .ok_or_else(|| anyhow::anyhow!("failed to fetch \"_superusers\" collection"))?;
    let otp = collection
        .auth_options()
        .map_err(|err| anyhow::anyhow!("failed to fetch \"_superusers\" collection: {err}"))?
        .otp
        .clone();

    if !otp.enabled {
        anyhow::bail!("OTP auth is not enabled for the _superusers collection");
    }

    let length = usize::try_from(otp.length).unwrap_or(0);
    let pass = ferrobase_auth::random::random_string_with_alphabet(
        length,
        ferrobase_auth::otp::OTP_ALPHABET,
    )?;
    let hash = ferrobase_auth::otp::hash_otp(&pass)?;

    let otp_id = random_alnum(15);
    let collection_id = collection.id.clone();
    let now = now_timestamp();
    let insert_id = otp_id.clone();
    app.db()
        .with_write(move |conn| {
            conn.execute(
                "INSERT INTO `_otps`
                    (id, collectionRef, recordRef, password, sentTo, created, updated)
                 VALUES (?1, ?2, ?3, ?4, '', ?5, ?5)",
                rusqlite::params![insert_id, collection_id, superuser_id, hash, now],
            )?;
            Ok(())
        })
        .await
        .map_err(|err| anyhow::anyhow!("failed to create OTP: {err}"))?;

    // Exact PocketBase output (`cmd/superuser.go`), including the blank line
    // after the validity duration.
    println!("Successfully created OTP for superuser {email:?}:");
    println!("├─ Id:    {otp_id}");
    println!("├─ Pass:  {pass}");
    println!("└─ Valid: {}s", otp.duration);
    println!();
    Ok(())
}

async fn exists(db: &ferrobase_db::Database, email: &str) -> anyhow::Result<bool> {
    let email = email.to_owned();
    let count = db
        .with_conn(move |conn| {
            conn.query_row(
                "SELECT COUNT(*) FROM `_superusers` WHERE email = ?1",
                [email],
                |row| row.get::<_, i64>(0),
            )
        })
        .await?;
    Ok(count > 0)
}

async fn ensure_present(db: &ferrobase_db::Database, email: &str) -> anyhow::Result<()> {
    if !exists(db, email).await? {
        anyhow::bail!("superuser with email {email:?} doesn't exist");
    }
    Ok(())
}

/// Counts the superusers, used for PocketBase's delete-last-account guard.
async fn count_superusers(db: &ferrobase_db::Database) -> anyhow::Result<i64> {
    db.with_conn(|conn| conn.query_row("SELECT COUNT(*) FROM `_superusers`", [], |row| row.get(0)))
        .await
        .map_err(Into::into)
}

async fn delete_superuser(db: &ferrobase_db::Database, email: &str) -> anyhow::Result<()> {
    let email = email.to_owned();
    db.with_write(move |conn| {
        conn.execute("DELETE FROM `_superusers` WHERE email = ?1", [&email])?;
        Ok(())
    })
    .await?;
    Ok(())
}

/// Changes a superuser's password from the CLI.
///
/// Mirrors PocketBase's record save hook (`onRecordSaveExecute` +
/// `registerOTPHooks`): a password change rotates `tokenKey` so every previously
/// issued JWT (including the one printed by an earlier login) is immediately
/// invalid, and every pending `_otps` row of the record is deleted so a
/// pre-existing OTP cannot be used to authenticate after the credential change
/// (findings F3/F4). The update and the OTP cleanup are one transaction.
async fn update_password(
    db: &ferrobase_db::Database,
    email: &str,
    password: &str,
) -> anyhow::Result<()> {
    use rusqlite::OptionalExtension;

    let hash = ferrobase_auth::password::hash_password(password)?;
    let token_key = random_alnum(50);
    let email = email.to_owned();
    let now = now_timestamp();
    db.with_write(move |conn| {
        let tx = conn.transaction()?;
        let id: Option<String> = tx
            .query_row(
                "SELECT id FROM `_superusers` WHERE email = ?1",
                rusqlite::params![email],
                |row| row.get(0),
            )
            .optional()?;
        if let Some(id) = id {
            tx.execute(
                "UPDATE `_superusers`
                    SET password = ?1, tokenKey = ?2, updated = ?3
                  WHERE id = ?4",
                rusqlite::params![hash, token_key, now, id],
            )?;
            // Go's `DeleteAllOTPsByRecord` scopes the cleanup to the
            // `(collectionRef, recordRef)` pair. Filtering only `recordRef`
            // would also delete OTPs that happen to share the record id in a
            // different auth collection.
            tx.execute(
                "DELETE FROM `_otps`
                  WHERE recordRef = ?1
                    AND collectionRef = (
                        SELECT id FROM `_collections` WHERE name = '_superusers'
                    )",
                rusqlite::params![id],
            )?;
        }
        tx.commit()?;
        Ok(())
    })
    .await?;
    Ok(())
}

async fn insert_superuser(
    db: &ferrobase_db::Database,
    email: &str,
    password: &str,
) -> anyhow::Result<()> {
    let id = random_alnum(15);
    let token_key = random_alnum(50);
    let hash = ferrobase_auth::password::hash_password(password)?;
    let now = now_timestamp();
    let email = email.to_owned();
    db.with_write(move |conn| {
        conn.execute(
            "INSERT INTO `_superusers`
                (id, password, tokenKey, email, emailVisibility, verified, created, updated)
             VALUES (?1, ?2, ?3, ?4, 0, 1, ?5, ?5)",
            rusqlite::params![id, hash, token_key, email, now],
        )?;
        // Go's superuser save hook removes the installer placeholder whenever
        // a different superuser is created (`core/record_model_superusers.go`).
        if !ferrobase_core::is_installer_email(&email) {
            conn.execute(
                "DELETE FROM `_superusers` WHERE email = ?1",
                [ferrobase_core::DEFAULT_INSTALLER_EMAIL],
            )?;
        }
        Ok(())
    })
    .await?;
    Ok(())
}

/// Creates PocketBase's placeholder installer superuser when the data
/// directory has no real superuser yet (`apis/installer.go`).
///
/// The account is created with a random password and token key, so it cannot be
/// used to log in; it only gives the dashboard installer flow a record to
/// authenticate as. A data dir that already contains a real superuser, or the
/// placeholder itself, is left untouched.
///
/// Returns `true` while the instance is still in installer mode (no real
/// superuser exists), which is what the `OnServe` event reports.
async fn ensure_installer_superuser(db: &ferrobase_db::Database) -> anyhow::Result<bool> {
    use rusqlite::OptionalExtension;

    let real_superusers: i64 = db
        .with_conn(|conn| {
            conn.query_row(
                "SELECT COUNT(*) FROM `_superusers` WHERE email != ?1",
                [ferrobase_core::DEFAULT_INSTALLER_EMAIL],
                |row| row.get(0),
            )
        })
        .await?;
    if real_superusers > 0 {
        return Ok(false);
    }

    let installer = db
        .with_conn(|conn| {
            conn.query_row(
                "SELECT id FROM `_superusers` WHERE email = ?1",
                [ferrobase_core::DEFAULT_INSTALLER_EMAIL],
                |row| row.get::<_, String>(0),
            )
            .optional()
        })
        .await?;
    if installer.is_some() {
        return Ok(true);
    }

    // Go: `NewRecord` (15-char lowercase id) + `SetRandomPassword`
    // (30-char random plain password, hashed on save) + `SetVerified(true)`.
    let id = random_alnum(15);
    let password = ferrobase_auth::random::random_string(30);
    let hash = ferrobase_auth::password::hash_password(&password)?;
    let token_key = ferrobase_auth::random::random_string(50);
    let now = now_timestamp();
    db.with_write(move |conn| {
        conn.execute(
            "INSERT INTO `_superusers`
                (id, password, tokenKey, email, emailVisibility, verified, created, updated)
             VALUES (?1, ?2, ?3, ?4, 0, 1, ?5, ?5)",
            rusqlite::params![
                id,
                hash,
                token_key,
                ferrobase_core::DEFAULT_INSTALLER_EMAIL,
                now
            ],
        )?;
        Ok(())
    })
    .await?;
    Ok(true)
}

fn random_alnum(length: usize) -> String {
    ferrobase_auth::random::random_string_with_alphabet(
        length,
        "abcdefghijklmnopqrstuvwxyz0123456789",
    )
    .unwrap_or_else(|_| "x".repeat(length))
}

fn now_timestamp() -> String {
    chrono::Utc::now()
        .format("%Y-%m-%d %H:%M:%S%.3fZ")
        .to_string()
}

/// Installs the PocketBase-style console logger (see [`logging`]).
///
/// Diagnostics always go to stderr; stdout stays reserved for command results.
/// The default levels are unchanged: `--dev` enables `debug`, normal operation
/// keeps `warn`, and `RUST_LOG` overrides either one. `FERROBASE_LOG_FORMAT=json`
/// switches to structured JSON lines.
fn init_tracing(dev: bool) {
    logging::init(dev);
}

/// Resolves on Ctrl+C (all platforms) or SIGTERM (Unix).
///
/// `docker stop` and `systemctl stop` send SIGTERM; handling it here means both
/// take the graceful path (stop the cron ticker, fire `OnTerminate`, release
/// SQLite) instead of being killed after the stop timeout.
async fn shutdown_signal() {
    let ctrl_c = async {
        if let Err(err) = tokio::signal::ctrl_c().await {
            tracing::error!(error = %err, "failed to install Ctrl+C handler");
        }
    };

    #[cfg(unix)]
    let terminate = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut signal) => {
                signal.recv().await;
            }
            Err(err) => {
                tracing::error!(error = %err, "failed to install SIGTERM handler");
                // Never resolve: keep Ctrl+C as the only shutdown path.
                std::future::pending::<()>().await;
            }
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        () = ctrl_c => {},
        () = terminate => {},
    }
    tracing::info!("Shutdown signal received");
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(args: &[&str]) -> Cli {
        Cli::try_parse_from(args).expect("parse")
    }

    fn parse_serve(args: &[&str]) -> (GlobalOptions, ServeArgs) {
        let cli = parse(args);
        let flags = cli.global_options();
        let command = cli
            .command
            .unwrap_or_else(|| Command::Serve(ServeArgs::defaults()));
        match command {
            Command::Serve(serve_args) => (flags, serve_args),
            other => panic!("expected serve command, got {other:?}"),
        }
    }

    #[test]
    fn parses_serve_flags() {
        let (flags, args) = parse_serve(&[
            "ferrobase",
            "serve",
            "--http",
            ":8090",
            "--dir",
            "/tmp/fb",
            "--dev",
        ]);

        assert_eq!(flags.dir, PathBuf::from("/tmp/fb"));
        assert!(flags.dev);
        assert_eq!(args.http.as_deref(), Some(":8090"));
    }

    #[test]
    fn bare_invocation_has_no_default_subcommand() {
        // PocketBase prints help on a bare invocation; it does not start the
        // server implicitly. `--dir` has no static default: it resolves to the
        // executable-adjacent `pb_data` only when omitted.
        let cli = parse(&["ferrobase"]);
        assert!(cli.command.is_none());
        assert_eq!(cli.dir, None);
        assert_eq!(cli.global_options().dir, ferrobase_core::default_data_dir());
    }

    #[test]
    fn accepts_global_dir_before_the_subcommand() {
        let cli = parse(&["ferrobase", "--dir", "/tmp/before", "migrate", "up"]);
        assert_eq!(cli.dir, Some(PathBuf::from("/tmp/before")));
        assert!(matches!(
            cli.command,
            Some(Command::Migrate(migrate::MigrateArgs {
                action: Some(migrate::MigrateAction::Up)
            }))
        ));
    }

    #[test]
    fn parses_migrate_actions() {
        let cli = parse(&["ferrobase", "migrate", "up", "--dir", "/tmp/fb"]);
        assert_eq!(cli.dir, Some(PathBuf::from("/tmp/fb")));
        assert!(matches!(
            cli.command,
            Some(Command::Migrate(migrate::MigrateArgs {
                action: Some(migrate::MigrateAction::Up)
            }))
        ));

        let cli = parse(&["ferrobase", "migrate", "down", "--dir", "/tmp/fb"]);
        match cli.command.unwrap() {
            Command::Migrate(args) => match args.action.unwrap() {
                migrate::MigrateAction::Down(down) => assert_eq!(down.steps, 1),
                other => panic!("expected down, got {other:?}"),
            },
            other => panic!("expected migrate, got {other:?}"),
        }

        let cli = parse(&["ferrobase", "migrate", "down", "3", "--dir", "/tmp/fb"]);
        match cli.command.unwrap() {
            Command::Migrate(args) => match args.action.unwrap() {
                migrate::MigrateAction::Down(down) => assert_eq!(down.steps, 3),
                other => panic!("expected down, got {other:?}"),
            },
            other => panic!("expected migrate, got {other:?}"),
        }

        let cli = parse(&["ferrobase", "migrate", "history", "--dir", "/tmp/fb"]);
        assert!(matches!(
            cli.command,
            Some(Command::Migrate(migrate::MigrateArgs {
                action: Some(migrate::MigrateAction::History)
            }))
        ));
    }

    #[test]
    fn parses_migrate_create_and_global_migrations_dir() {
        let cli = parse(&["ferrobase", "migrate", "create", "add_widgets"]);
        assert_eq!(cli.migrations_dir, None);
        match cli.command.unwrap() {
            Command::Migrate(args) => match args.action.unwrap() {
                migrate::MigrateAction::Create(create) => {
                    assert_eq!(create.name, "add_widgets");
                }
                other => panic!("expected create, got {other:?}"),
            },
            other => panic!("expected migrate, got {other:?}"),
        }

        // `--migrationsDir` is PocketBase's global persistent flag; Ferrobase
        // accepts it and `migrate create` writes its Rust stub there.
        let cli = parse(&[
            "ferrobase",
            "migrate",
            "create",
            "add_widgets",
            "--migrationsDir",
            "/tmp/migrations",
        ]);
        assert_eq!(cli.migrations_dir, Some(PathBuf::from("/tmp/migrations")));
        assert!(matches!(
            cli.command,
            Some(Command::Migrate(migrate::MigrateArgs {
                action: Some(migrate::MigrateAction::Create(_))
            }))
        ));
    }

    #[test]
    fn parses_superuser_with_global_dir() {
        let cli = parse(&[
            "ferrobase",
            "--dir",
            "/tmp/fb",
            "superuser",
            "create",
            "a@b.co",
            "secret",
        ]);
        assert_eq!(cli.dir, Some(PathBuf::from("/tmp/fb")));
        assert!(matches!(
            cli.command,
            Some(Command::Superuser(SuperuserArgs {
                action: Some(SuperuserAction::Create { .. })
            }))
        ));
    }

    #[test]
    fn superuser_without_action_parses_and_prints_help() {
        let cli = parse(&["ferrobase", "superuser"]);
        assert!(matches!(
            cli.command,
            Some(Command::Superuser(SuperuserArgs { action: None }))
        ));
    }

    #[test]
    fn parses_update_and_rejects_it_at_runtime() {
        let cli = parse(&["ferrobase", "update", "--backup=false"]);
        assert!(matches!(cli.command, Some(Command::Update(_))));
    }

    #[test]
    fn migrations_dir_is_global_and_accepted_without_js_files() {
        // PocketBase accepts any `--migrationsDir`; only `.js`/`.ts` files are
        // something Ferrobase must refuse to skip. An empty/missing directory
        // (or one with Rust stubs) resolves fine.
        let cli = parse(&[
            "ferrobase",
            "serve",
            "--migrationsDir",
            "/srv/pb_migrations",
        ]);
        assert_eq!(
            cli.migrations_dir,
            Some(PathBuf::from("/srv/pb_migrations"))
        );
        let flags = cli.global_options();
        let args = match cli.command.unwrap() {
            Command::Serve(args) => args,
            other => panic!("expected serve, got {other:?}"),
        };
        resolve_serve(&flags, &args).expect("an empty/missing migrations dir is accepted");
    }

    #[test]
    fn unknown_commands_are_captured_for_go_wording() {
        let cli = parse(&["ferrobase", "nope"]);
        match cli.command.unwrap() {
            Command::External(args) => assert_eq!(args, ["nope"]),
            other => panic!("expected external command, got {other:?}"),
        }

        let cli = parse(&["ferrobase", "migrate", "bogus"]);
        match cli.command.unwrap() {
            Command::Migrate(args) => match args.action.unwrap() {
                migrate::MigrateAction::External(args) => assert_eq!(args, ["bogus"]),
                other => panic!("expected external migrate action, got {other:?}"),
            },
            other => panic!("expected migrate, got {other:?}"),
        }
    }

    #[test]
    fn version_flags_follow_pocketbase() {
        // `-v`/`--version` exit 0 and print `<name> version <version>`.
        for args in [["ferrobase", "-v"], ["ferrobase", "--version"]] {
            let err = Cli::try_parse_from(args).expect_err("version exits parsing");
            assert_eq!(err.kind(), clap::error::ErrorKind::DisplayVersion);
            assert!(
                err.to_string().contains("ferrobase version"),
                "unexpected version text: {err}"
            );
        }

        // Go treats `-V` as an unknown (ignored) flag and prints the root help.
        let err = Cli::try_parse_from(["ferrobase", "-V"]).expect_err("help exits parsing");
        assert_eq!(err.kind(), clap::error::ErrorKind::DisplayHelp);
    }

    #[test]
    fn parses_encryption_env_global_flag() {
        // Before the subcommand, like PocketBase's persistent flag.
        let cli = parse(&[
            "ferrobase",
            "--encryptionEnv",
            "PB_ENC_KEY",
            "serve",
            "--http",
            ":8090",
        ]);
        assert_eq!(cli.encryption_env.as_deref(), Some("PB_ENC_KEY"));
        assert!(matches!(cli.command, Some(Command::Serve(_))));

        // After the subcommand and with `=` syntax.
        let cli = parse(&["ferrobase", "serve", "--encryptionEnv=PB_ENC_KEY_2"]);
        assert_eq!(cli.encryption_env.as_deref(), Some("PB_ENC_KEY_2"));

        // Accepted by other subcommands too (global flag).
        let cli = parse(&[
            "ferrobase",
            "migrate",
            "up",
            "--encryptionEnv",
            "PB_ENC_KEY_3",
        ]);
        assert_eq!(cli.encryption_env.as_deref(), Some("PB_ENC_KEY_3"));
    }

    #[test]
    fn encryption_env_flag_reaches_config() {
        let (flags, _) = parse_serve(&["ferrobase", "serve", "--encryptionEnv", "PB_ENC_KEY"]);
        let config = flags.base_config("127.0.0.1:0".parse().unwrap());

        assert_eq!(config.encryption_env.as_deref(), Some("PB_ENC_KEY"));
        // The name is stored in Config; the value is resolved at load/save.
        assert_eq!(config.settings_encryption().key(), None);
    }

    #[test]
    fn omitted_encryption_env_keeps_plain_settings() {
        let (flags, _) = parse_serve(&["ferrobase", "serve"]);
        let config = flags.base_config("127.0.0.1:0".parse().unwrap());
        assert_eq!(config.encryption_env, None);
        assert!(!config.settings_encryption().is_enabled());
    }

    #[test]
    fn serve_defaults_match_pocketbase() {
        let (flags, args) = parse_serve(&["ferrobase", "serve"]);
        let setup = resolve_serve(&flags, &args).expect("resolve");
        let config = setup.config;
        let domains = setup.domains;

        assert!(!flags.dev);
        assert!(flags.automigrate);
        assert!(flags.index_fallback);
        assert_eq!(flags.query_timeout, Duration::from_secs(30));
        assert_eq!(config.http_addr, "127.0.0.1:8090".parse().unwrap());
        assert_eq!(config.allowed_origins, vec!["*"]);
        assert_eq!(
            config.public_dir,
            ferrobase_core::config::default_public_dir().expect("executable dir")
        );
        assert!(config.index_fallback);
        assert_eq!(config.query_timeout, Duration::from_secs(30));
        assert!(domains.is_empty());
    }

    #[test]
    fn parses_global_serve_flags_and_maps_them_to_config() {
        let (flags, args) = parse_serve(&[
            "ferrobase",
            "serve",
            "--http",
            ":9000",
            "--dir",
            "/tmp/fb",
            "--dev",
            "--queryTimeout",
            "7",
            "--publicDir",
            "/srv/www",
            "--indexFallback=false",
            "--origins",
            "https://a.example, https://b.example",
            "--encryptionEnv",
            "PB_ENC_KEY",
        ]);
        let config = resolve_serve(&flags, &args).expect("resolve").config;

        assert!(flags.dev);
        assert_eq!(flags.query_timeout, Duration::from_secs(7));
        assert!(!flags.index_fallback);
        assert_eq!(config.http_addr, "0.0.0.0:9000".parse().unwrap());
        assert_eq!(config.public_dir, PathBuf::from("/srv/www"));
        assert!(!config.index_fallback);
        assert_eq!(config.query_timeout, Duration::from_secs(7));
        assert_eq!(
            config.allowed_origins,
            vec!["https://a.example", "https://b.example"]
        );
        assert_eq!(config.encryption_env.as_deref(), Some("PB_ENC_KEY"));
    }

    #[test]
    fn dev_and_automigrate_are_global_bool_flags() {
        // Bare and `=false` forms, before and after the subcommand.
        let (flags, _) = parse_serve(&["ferrobase", "--dev", "serve"]);
        assert!(flags.dev);

        let (flags, _) = parse_serve(&["ferrobase", "serve", "--dev=false"]);
        assert!(!flags.dev);

        let (flags, _) = parse_serve(&["ferrobase", "--automigrate=false", "serve"]);
        assert!(!flags.automigrate);

        let (flags, _) = parse_serve(&["ferrobase", "serve", "--automigrate"]);
        assert!(flags.automigrate);
    }

    #[test]
    fn automigrate_dry_run_is_a_global_bool_flag() {
        // Dry run defaults to off and accepts the bare and `=false` forms.
        let (flags, _) = parse_serve(&["ferrobase", "serve"]);
        assert!(!flags.automigrate_dry_run);

        let (flags, _) = parse_serve(&["ferrobase", "--automigrateDryRun", "serve"]);
        assert!(flags.automigrate_dry_run);

        let (flags, _) = parse_serve(&["ferrobase", "serve", "--automigrateDryRun=false"]);
        assert!(!flags.automigrate_dry_run);
    }

    #[test]
    fn index_fallback_defaults_true_and_accepts_false() {
        let (flags, args) = parse_serve(&["ferrobase", "serve"]);
        assert!(flags.index_fallback);
        let config = resolve_serve(&flags, &args).expect("resolve").config;
        assert!(config.index_fallback);

        let (flags, args) = parse_serve(&["ferrobase", "serve", "--indexFallback=false"]);
        assert!(!flags.index_fallback);
        let config = resolve_serve(&flags, &args).expect("resolve").config;
        assert!(!config.index_fallback);

        let (flags, _) = parse_serve(&["ferrobase", "serve", "--indexFallback"]);
        assert!(flags.index_fallback);
    }

    #[test]
    fn query_timeout_zero_falls_back_to_thirty_seconds() {
        let (flags, args) = parse_serve(&["ferrobase", "serve", "--queryTimeout", "0"]);
        let config = resolve_serve(&flags, &args).expect("resolve").config;
        assert_eq!(config.query_timeout, Duration::from_secs(30));
    }

    #[test]
    fn query_timeout_negative_falls_back_to_thirty_seconds() {
        // Go's `BaseAppConfig` treats every `<= 0` value as the default, and
        // its `int` flag accepts negative values in both `--flag=-1` and
        // `--flag -1` forms.
        for arguments in [
            vec!["ferrobase", "serve", "--queryTimeout=-1"],
            vec!["ferrobase", "serve", "--queryTimeout", "-1"],
        ] {
            let (flags, args) = parse_serve(&arguments);
            assert_eq!(flags.query_timeout, Duration::from_secs(30));
            let config = resolve_serve(&flags, &args).expect("resolve").config;
            assert_eq!(config.query_timeout, Duration::from_secs(30));
        }
    }

    #[test]
    fn origins_default_comma_split_and_empty_reset() {
        let (_, args) = parse_serve(&["ferrobase", "serve"]);
        assert_eq!(normalize_origins(&args.origins), vec!["*"]);

        let (flags, args) = parse_serve(&[
            "ferrobase",
            "serve",
            "--origins",
            "https://a.example,https://b.example",
        ]);
        let config = resolve_serve(&flags, &args).expect("resolve").config;
        assert_eq!(
            config.allowed_origins,
            vec!["https://a.example", "https://b.example"]
        );

        // PocketBase's StringSlice + Serve fall back to `*` when empty.
        let (flags, args) = parse_serve(&["ferrobase", "serve", "--origins", ""]);
        let config = resolve_serve(&flags, &args).expect("resolve").config;
        assert_eq!(config.allowed_origins, vec!["*"]);
    }

    #[test]
    fn domain_args_change_the_http_default_and_enable_tls() {
        let (flags, args) = parse_serve(&["ferrobase", "serve", "example.com"]);
        let setup = resolve_serve(&flags, &args).expect("resolve");
        assert_eq!(setup.domains, vec!["example.com"]);
        assert_eq!(setup.config.http_addr, "0.0.0.0:80".parse().unwrap());
        // PocketBase defaults HTTPS to :443 whenever domain args are given,
        // even without an explicit --https.
        assert_eq!(setup.https_addr, Some("0.0.0.0:443".parse().unwrap()));

        let (flags, args) = parse_serve(&[
            "ferrobase",
            "serve",
            "example.com,www.example.com",
            "--http",
            "127.0.0.1:9543",
        ]);
        let setup = resolve_serve(&flags, &args).expect("resolve");
        assert_eq!(setup.domains, vec!["example.com", "www.example.com"]);
        assert_eq!(setup.config.http_addr, "127.0.0.1:9543".parse().unwrap());
        assert_eq!(setup.https_addr, Some("0.0.0.0:443".parse().unwrap()));
    }

    #[test]
    fn https_flag_is_resolved_and_keeps_the_http_redirect_listener() {
        let (flags, args) = parse_serve(&["ferrobase", "serve", "--https", ":8443"]);
        let setup = resolve_serve(&flags, &args).expect("resolve");
        assert_eq!(setup.https_addr, Some("0.0.0.0:8443".parse().unwrap()));
        // Go keeps the HTTP default (127.0.0.1:8090) for the redirect server.
        assert_eq!(setup.config.http_addr, "127.0.0.1:8090".parse().unwrap());

        let (flags, args) = parse_serve(&[
            "ferrobase",
            "serve",
            "--https",
            "127.0.0.1:9443",
            "--http",
            "127.0.0.1:9080",
        ]);
        let setup = resolve_serve(&flags, &args).expect("resolve");
        assert_eq!(setup.https_addr, Some("127.0.0.1:9443".parse().unwrap()));
        assert_eq!(setup.config.http_addr, "127.0.0.1:9080".parse().unwrap());
    }

    #[test]
    fn empty_https_means_no_tls_only_without_domains() {
        let (flags, args) = parse_serve(&["ferrobase", "serve", "--https", ""]);
        let setup = resolve_serve(&flags, &args).expect("resolve");
        assert_eq!(setup.https_addr, None);

        // Go's cmd/serve.go fills the HTTPS default back in for domains.
        let (flags, args) = parse_serve(&["ferrobase", "serve", "example.com", "--https", ""]);
        let setup = resolve_serve(&flags, &args).expect("resolve");
        assert_eq!(setup.https_addr, Some("0.0.0.0:443".parse().unwrap()));
    }

    #[test]
    fn hooks_flags_are_rejected_or_accepted_explicitly() {
        let (flags, args) = parse_serve(&["ferrobase", "serve", "--hooksDir", "pb_hooks"]);
        let err = resolve_serve(&flags, &args).expect_err("hooksDir must be rejected");
        assert!(err.to_string().contains("no JavaScript hooks"));

        let (flags, _) = parse_serve(&["ferrobase", "serve", "--hooksPool", "4"]);
        assert_eq!(flags.hooks_pool, Some(4));

        let (flags, _) = parse_serve(&["ferrobase", "serve", "--hooksWatch=false"]);
        assert_eq!(flags.hooks_watch, Some(false));
    }

    #[test]
    fn parses_superuser_ips() {
        let cli = parse(&["ferrobase", "superuser", "ips", "127.0.0.1", "10.0.0.0/24"]);
        match cli.command.unwrap() {
            Command::Superuser(SuperuserArgs {
                action: Some(SuperuserAction::Ips { ips }),
            }) => assert_eq!(ips, vec!["127.0.0.1", "10.0.0.0/24"]),
            other => panic!("expected ips, got {other:?}"),
        }

        let cli = parse(&["ferrobase", "superuser", "ips"]);
        match cli.command.unwrap() {
            Command::Superuser(SuperuserArgs {
                action: Some(SuperuserAction::Ips { ips }),
            }) => assert!(ips.is_empty()),
            other => panic!("expected ips, got {other:?}"),
        }
    }

    #[test]
    fn parses_superuser_otp_with_and_without_email() {
        let cli = parse(&[
            "ferrobase",
            "superuser",
            "otp",
            "a@b.co",
            "--dir",
            "/tmp/fb",
        ]);
        assert_eq!(cli.dir, Some(PathBuf::from("/tmp/fb")));
        match cli.command.unwrap() {
            Command::Superuser(SuperuserArgs {
                action: Some(SuperuserAction::Otp { email }),
            }) => assert_eq!(email.as_deref(), Some("a@b.co")),
            other => panic!("expected otp, got {other:?}"),
        }

        let cli = parse(&["ferrobase", "superuser", "otp"]);
        match cli.command.unwrap() {
            Command::Superuser(SuperuserArgs {
                action: Some(SuperuserAction::Otp { email }),
            }) => assert_eq!(email, None),
            other => panic!("expected otp, got {other:?}"),
        }
    }

    /// A bind failure must still run the lifecycle teardown.
    ///
    /// This is the regression that `Arc::try_unwrap(app)` caused: the router
    /// (and the request-log writer) keep an `Arc`, so the old serve path
    /// skipped `App::shutdown` and `on_terminate` never fired. The test drives
    /// `run_until_shutdown` -- the exact wrapper the server uses -- with an
    /// already-occupied port, so the listener bind fails and the wrapper must
    /// still flush, terminate and clear.
    #[tokio::test]
    async fn bind_failure_fires_lifecycle_with_an_extra_app_holder() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::time::{SystemTime, UNIX_EPOCH};

        // Occupy a port so `serve_http` fails before serving anything.
        let occupied = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("occupy an ephemeral port");
        let busy_addr = occupied.local_addr().expect("busy port address");

        let dir = std::env::temp_dir().join(format!(
            "ferrobase-cli-teardown-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = tokio::fs::remove_dir_all(&dir).await;

        let config = Config::new(&dir, "127.0.0.1:0".parse().unwrap(), true);
        let mut app = App::new(config);
        let terminated = Arc::new(AtomicUsize::new(0));
        let cleared = Arc::new(AtomicUsize::new(0));
        let terminated_counter = Arc::clone(&terminated);
        app.hooks_mut().on_terminate.bind(move |_| {
            terminated_counter.fetch_add(1, Ordering::SeqCst);
            Ok(())
        });
        let cleared_counter = Arc::clone(&cleared);
        app.hooks_mut().on_bootstrap_clear.bind(move |_| {
            cleared_counter.fetch_add(1, Ordering::SeqCst);
            Ok(())
        });
        app.bootstrap().await.expect("bootstrap");

        let app = Arc::new(app);
        let (router, request_log) =
            ferrobase_api::router_with_request_log(Arc::clone(&app), Duration::from_millis(20));
        // The router and this explicit holder both keep `Arc<App>` alive, which
        // is the production situation that made `try_unwrap` fail.
        let extra_holder = Arc::clone(&app);

        let result = run_until_shutdown(&app, &request_log, busy_addr, &dir, router).await;

        assert!(result.is_err(), "a busy port must fail the serve command");
        assert_eq!(terminated.load(Ordering::SeqCst), 1);
        assert_eq!(cleared.load(Ordering::SeqCst), 1);
        assert!(!app.is_bootstrapped());
        assert!(app.try_db().expect("handle kept").is_closed().await);

        drop(extra_holder);
        drop(occupied);
        drop(app);
        let _ = tokio::fs::remove_dir_all(&dir).await;
    }
}
