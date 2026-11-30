//! Ferrobase CLI.
//!
//! Flags intentionally mirror PocketBase where they still make sense:
//! `serve --http=... --dir=... --dev`. `--hooksDir` is rejected with an explicit
//! message because Ferrobase has no JavaScript hooks.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;

use clap::{Args, Parser, Subcommand};
use ferrobase_core::{App, Config, parse_http_addr};
use tracing_subscriber::EnvFilter;

#[derive(Debug, Parser)]
#[command(
    name = "ferrobase",
    version,
    about = "Ferrobase — the iron box for your data (PocketBase-compatible BaaS in Rust)"
)]
struct Cli {
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Starts the HTTP server (default command).
    Serve(ServeArgs),
}

#[derive(Debug, Args)]
struct ServeArgs {
    /// HTTP listen address, e.g. 127.0.0.1:8090 or :8090.
    #[arg(long, default_value = "127.0.0.1:8090", value_name = "ADDR")]
    http: String,

    /// Data directory (PocketBase-compatible, defaults to pb_data).
    #[arg(long, default_value = "pb_data", value_name = "DIR")]
    dir: PathBuf,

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
            dir: PathBuf::from("pb_data"),
            dev: false,
            hooks_dir: None,
        }
    }
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let cli = Cli::parse();
    let command = cli
        .command
        .unwrap_or_else(|| Command::Serve(ServeArgs::defaults()));

    match command {
        Command::Serve(args) => serve(args).await,
    }
}

async fn serve(args: ServeArgs) -> anyhow::Result<()> {
    if let Some(dir) = args.hooks_dir {
        anyhow::bail!(
            "--hooksDir={} is not supported: Ferrobase has no JavaScript hooks; \
             compile a Rust Plugin into the binary instead",
            dir.display()
        );
    }

    init_tracing(args.dev);

    let addr: SocketAddr = parse_http_addr(&args.http)?;
    let config = Config::new(&args.dir, addr, args.dev);

    let mut app = App::new(config);
    app.bootstrap().await?;

    let listener = tokio::net::TcpListener::bind(addr).await?;
    let local_addr = listener.local_addr()?;
    tracing::info!(address = %local_addr, "Server started");

    let app = Arc::new(app);
    let router = ferrobase_api::router(Arc::clone(&app));

    axum::serve(listener, router)
        .with_graceful_shutdown(shutdown_signal())
        .await?;

    if let Ok(mut app) = Arc::try_unwrap(app) {
        app.shutdown();
    }
    Ok(())
}

fn init_tracing(dev: bool) {
    let default_level = if dev { "debug" } else { "info" };
    let filter = EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| EnvFilter::new(format!("ferrobase={default_level},info")));

    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_target(false)
        .try_init();
}

async fn shutdown_signal() {
    if let Err(err) = tokio::signal::ctrl_c().await {
        tracing::error!(error = %err, "failed to install Ctrl+C handler");
    }
    tracing::info!("Shutdown signal received");
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[test]
    fn parses_serve_flags() {
        let cli = Cli::try_parse_from([
            "ferrobase",
            "serve",
            "--http",
            ":8090",
            "--dir",
            "/tmp/fb",
            "--dev",
        ])
        .expect("parse");

        match cli.command.unwrap() {
            Command::Serve(args) => {
                assert_eq!(args.http, ":8090");
                assert_eq!(args.dir, PathBuf::from("/tmp/fb"));
                assert!(args.dev);
            }
        }
    }

    #[test]
    fn parses_no_subcommand_as_default_serve() {
        let cli = Cli::try_parse_from(["ferrobase"]).expect("parse");
        assert!(cli.command.is_none());
    }
}
