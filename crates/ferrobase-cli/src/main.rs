//! Ferrobase CLI.
//!
//! Flags intentionally mirror PocketBase where they still make sense:
//! `serve --http=... --dev`, `superuser ...` and `migrate ...`. `--dir` is a
//! global flag, so it is accepted both before and after the subcommand like
//! PocketBase's persistent flags. `--hooksDir` is rejected with an explicit
//! message because Ferrobase has no JavaScript hooks.

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use clap::{Args, Parser, Subcommand};
use ferrobase_core::{App, Config, parse_http_addr};
use tracing_subscriber::EnvFilter;

mod migrate;
mod migrations;

#[derive(Debug, Parser)]
#[command(
    name = "ferrobase",
    version,
    about = "Ferrobase — the iron box for your data (PocketBase-compatible BaaS in Rust)"
)]
struct Cli {
    /// Data directory (PocketBase-compatible, defaults to pb_data).
    #[arg(long, global = true, default_value = "pb_data", value_name = "DIR")]
    dir: PathBuf,

    /// Name of the environment variable whose 32-character value is used as
    /// the AES-256-GCM key for the stored settings (PocketBase-compatible).
    #[arg(long = "encryptionEnv", global = true, value_name = "ENV")]
    encryption_env: Option<String>,

    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Starts the HTTP server (default command).
    Serve(ServeArgs),
    /// Manage superusers.
    Superuser(SuperuserArgs),
    /// Manage the migration history (`up`, `down`, `history`, `create`).
    Migrate(migrate::MigrateArgs),
}

#[derive(Debug, Args)]
struct SuperuserArgs {
    #[command(subcommand)]
    action: SuperuserAction,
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
    #[arg(long, default_value = "127.0.0.1:8090", value_name = "ADDR")]
    http: String,

    /// Development mode (verbose logs).
    #[arg(long)]
    dev: bool,

    /// Rejected: Ferrobase has no JavaScript hooks. Use Rust plugins instead.
    #[arg(long = "hooksDir", value_name = "DIR")]
    hooks_dir: Option<PathBuf>,
}

impl ServeArgs {
    fn defaults() -> Self {
        Self {
            http: "127.0.0.1:8090".to_owned(),
            dev: false,
            hooks_dir: None,
        }
    }
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let Cli {
        dir,
        command,
        encryption_env,
    } = Cli::parse();
    let command = command.unwrap_or_else(|| Command::Serve(ServeArgs::defaults()));

    match command {
        Command::Serve(args) => serve(args, dir, encryption_env.as_deref()).await,
        Command::Superuser(args) => superuser(args, dir, encryption_env.as_deref()).await,
        Command::Migrate(args) => migrate::run(dir, args).await,
    }
}

/// Builds the runtime config shared by commands that bootstrap an [`App`].
fn build_config(dir: &Path, addr: SocketAddr, dev: bool, encryption_env: Option<&str>) -> Config {
    let mut config = Config::new(dir, addr, dev);
    if let Some(env_name) = encryption_env {
        config = config.with_encryption_env(env_name);
    }
    config
}

async fn serve(args: ServeArgs, dir: PathBuf, encryption_env: Option<&str>) -> anyhow::Result<()> {
    if let Some(dir) = args.hooks_dir {
        anyhow::bail!(
            "--hooksDir={} is not supported: Ferrobase has no JavaScript hooks; \
             compile a Rust Plugin into the binary instead",
            dir.display()
        );
    }

    init_tracing(args.dev);

    let addr: SocketAddr = parse_http_addr(&args.http)?;
    let config = build_config(&dir, addr, args.dev, encryption_env);

    let mut app = App::new(config);
    app.bootstrap().await?;
    // PocketBase starts its cron ticker on `OnServe`; bootstrapping only
    // registers the default jobs.
    app.start_cron()?;

    let listener = tokio::net::TcpListener::bind(addr).await?;
    let local_addr = listener.local_addr()?;
    tracing::info!(address = %local_addr, "Server started");

    let app = Arc::new(app);
    let router = ferrobase_api::router(Arc::clone(&app));

    // Expose the peer address so request logs can record `remoteIP` like
    // PocketBase does.
    axum::serve(
        listener,
        router.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(shutdown_signal())
    .await?;

    // `OnBootstrapClear`/`OnTerminate` stop the ticker before the app is
    // released.
    app.stop_cron();
    if let Ok(mut app) = Arc::try_unwrap(app) {
        app.shutdown();
    }
    Ok(())
}

async fn superuser(
    args: SuperuserArgs,
    dir: PathBuf,
    encryption_env: Option<&str>,
) -> anyhow::Result<()> {
    init_tracing(false);
    let addr: SocketAddr = parse_http_addr("127.0.0.1:0")?;
    let mut app = App::new(build_config(&dir, addr, false, encryption_env));
    app.bootstrap().await?;
    let db = app.db();

    match args.action {
        SuperuserAction::Create { email, password } => {
            ensure_absent(db, &email).await?;
            insert_superuser(db, &email, &password).await?;
            println!("Successfully created superuser {email}");
        }
        SuperuserAction::Update { email, password } => {
            ensure_present(db, &email).await?;
            update_password(db, &email, &password).await?;
            println!("Successfully updated superuser {email}");
        }
        SuperuserAction::Upsert { email, password } => {
            if exists(db, &email).await? {
                update_password(db, &email, &password).await?;
            } else {
                insert_superuser(db, &email, &password).await?;
            }
            println!("Successfully upserted superuser {email}");
        }
        SuperuserAction::Delete { email } => {
            ensure_present(db, &email).await?;
            db.with_write(|conn| {
                conn.execute("DELETE FROM `_superusers` WHERE email = ?1", [&email])?;
                Ok(())
            })
            .await?;
            println!("Successfully deleted superuser {email}");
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

/// Updates `settings.superuserIPs` with the exact `ips` arguments (empty clears).
async fn update_superuser_ips(app: &App, ips: &[String]) -> anyhow::Result<()> {
    let mut settings = (*app.settings()).clone();
    settings.superuser_ips = ips.to_vec();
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
    if email.is_empty() || !ferrobase_api::email_api::is_valid_email(email) {
        anyhow::bail!("invalid or missing email address");
    }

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

async fn ensure_absent(db: &ferrobase_db::Database, email: &str) -> anyhow::Result<()> {
    if exists(db, email).await? {
        anyhow::bail!("superuser with email {email} already exists");
    }
    Ok(())
}

async fn ensure_present(db: &ferrobase_db::Database, email: &str) -> anyhow::Result<()> {
    if !exists(db, email).await? {
        anyhow::bail!("superuser with email {email} doesn't exist");
    }
    Ok(())
}

async fn update_password(
    db: &ferrobase_db::Database,
    email: &str,
    password: &str,
) -> anyhow::Result<()> {
    let hash = ferrobase_auth::password::hash_password(password)?;
    let email = email.to_owned();
    let now = now_timestamp();
    db.with_write(move |conn| {
        conn.execute(
            "UPDATE `_superusers` SET password = ?1, updated = ?2 WHERE email = ?3",
            rusqlite::params![hash, now, email],
        )?;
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
        Ok(())
    })
    .await?;
    Ok(())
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

fn init_tracing(dev: bool) {
    let default_level = if dev { "debug" } else { "info" };
    let filter = EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| EnvFilter::new(format!("ferrobase={default_level},info")));

    // PocketBase writes diagnostics to stderr; keeping stdout clean lets shell
    // scripts consume command results (OTP id/pass, settings tree) directly.
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_target(false)
        .with_writer(std::io::stderr)
        .try_init();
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

    #[test]
    fn parses_serve_flags() {
        let cli = parse(&[
            "ferrobase",
            "serve",
            "--http",
            ":8090",
            "--dir",
            "/tmp/fb",
            "--dev",
        ]);

        assert_eq!(cli.dir, PathBuf::from("/tmp/fb"));
        match cli.command.unwrap() {
            Command::Serve(args) => {
                assert_eq!(args.http, ":8090");
                assert!(args.dev);
            }
            other => panic!("expected serve command, got {other:?}"),
        }
    }

    #[test]
    fn parses_no_subcommand_as_default_serve() {
        let cli = parse(&["ferrobase"]);
        assert!(cli.command.is_none());
        assert_eq!(cli.dir, PathBuf::from("pb_data"));
    }

    #[test]
    fn accepts_global_dir_before_the_subcommand() {
        let cli = parse(&["ferrobase", "--dir", "/tmp/before", "migrate", "up"]);
        assert_eq!(cli.dir, PathBuf::from("/tmp/before"));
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
        assert_eq!(cli.dir, PathBuf::from("/tmp/fb"));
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
    fn parses_migrate_create_with_default_and_custom_dir() {
        let cli = parse(&["ferrobase", "migrate", "create", "add_widgets"]);
        match cli.command.unwrap() {
            Command::Migrate(args) => match args.action.unwrap() {
                migrate::MigrateAction::Create(create) => {
                    assert_eq!(create.name, "add_widgets");
                    assert_eq!(
                        create.migrations_dir,
                        PathBuf::from(migrate::DEFAULT_MIGRATIONS_DIR)
                    );
                }
                other => panic!("expected create, got {other:?}"),
            },
            other => panic!("expected migrate, got {other:?}"),
        }

        let cli = parse(&[
            "ferrobase",
            "migrate",
            "create",
            "add_widgets",
            "--migrationsDir",
            "/tmp/migrations",
        ]);
        match cli.command.unwrap() {
            Command::Migrate(args) => match args.action.unwrap() {
                migrate::MigrateAction::Create(create) => {
                    assert_eq!(create.migrations_dir, PathBuf::from("/tmp/migrations"));
                }
                other => panic!("expected create, got {other:?}"),
            },
            other => panic!("expected migrate, got {other:?}"),
        }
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
        assert_eq!(cli.dir, PathBuf::from("/tmp/fb"));
        assert!(matches!(
            cli.command,
            Some(Command::Superuser(SuperuserArgs {
                action: SuperuserAction::Create { .. }
            }))
        ));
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
        let cli = parse(&["ferrobase", "serve", "--encryptionEnv", "PB_ENC_KEY"]);
        let config = build_config(
            &cli.dir,
            "127.0.0.1:0".parse().unwrap(),
            false,
            cli.encryption_env.as_deref(),
        );

        assert_eq!(config.encryption_env.as_deref(), Some("PB_ENC_KEY"));
        // The name is stored in Config; the value is resolved at load/save.
        assert_eq!(config.settings_encryption().key(), None);
    }

    #[test]
    fn omitted_encryption_env_keeps_plain_settings() {
        let cli = parse(&["ferrobase", "serve"]);
        let config = build_config(&cli.dir, "127.0.0.1:0".parse().unwrap(), false, None);
        assert_eq!(config.encryption_env, None);
        assert!(!config.settings_encryption().is_enabled());
    }

    #[test]
    fn parses_superuser_ips() {
        let cli = parse(&["ferrobase", "superuser", "ips", "127.0.0.1", "10.0.0.0/24"]);
        match cli.command.unwrap() {
            Command::Superuser(SuperuserArgs {
                action: SuperuserAction::Ips { ips },
            }) => assert_eq!(ips, vec!["127.0.0.1", "10.0.0.0/24"]),
            other => panic!("expected ips, got {other:?}"),
        }

        let cli = parse(&["ferrobase", "superuser", "ips"]);
        match cli.command.unwrap() {
            Command::Superuser(SuperuserArgs {
                action: SuperuserAction::Ips { ips },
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
        assert_eq!(cli.dir, PathBuf::from("/tmp/fb"));
        match cli.command.unwrap() {
            Command::Superuser(SuperuserArgs {
                action: SuperuserAction::Otp { email },
            }) => assert_eq!(email.as_deref(), Some("a@b.co")),
            other => panic!("expected otp, got {other:?}"),
        }

        let cli = parse(&["ferrobase", "superuser", "otp"]);
        match cli.command.unwrap() {
            Command::Superuser(SuperuserArgs {
                action: SuperuserAction::Otp { email },
            }) => assert_eq!(email, None),
            other => panic!("expected otp, got {other:?}"),
        }
    }
}
