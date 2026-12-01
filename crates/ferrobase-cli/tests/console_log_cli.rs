//! End-to-end console log test for `ferrobase serve --dev`.
//!
//! Drives the real binary with stderr captured to a file (a pipe/file is not a
//! TTY, so the printer must emit plain text) and checks the PocketBase format:
//!
//! * the startup `INFO Server started` line plus its `└─ map[address:...]` tree;
//! * an accepted request activity log (`INFO GET /api/health`) with no data
//!   tree, like upstream success logs;
//! * a failed request (`GET /api/logs` without a token) as
//!   `ERROR GET /api/logs` with the `└─` error line.

use std::fs;
use std::io::{Read as _, Write as _};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

const BIN: &str = env!("CARGO_BIN_EXE_ferrobase");

/// Kills the server when the test ends (assertion failure included).
struct ServerGuard(Child);

impl Drop for ServerGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn temp_dir(name: &str) -> PathBuf {
    // Nest the data dir so PocketBase's default migrations directory resolves
    // to a private parent instead of an unrelated `/tmp/pb_migrations`.
    let base = std::env::temp_dir().join(format!("ferrobase-cli-console-{}", std::process::id()));
    let dir = base.join(format!(
        "{name}-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .expect("bind ephemeral port")
        .local_addr()
        .unwrap()
        .port()
}

fn read_log(path: &Path) -> String {
    fs::read_to_string(path).unwrap_or_default()
}

/// Polls the captured stderr until `needle` appears or `timeout` expires.
///
/// A debug build bootstraps the schema and hashes the installer superuser
/// password, which can take a while under load; the timeout is generous so a
/// slow machine fails on a real regression rather than on startup time.
fn wait_for_line(log_path: &Path, needle: &str) -> String {
    let deadline = Instant::now() + Duration::from_secs(90);
    loop {
        let log = read_log(log_path);
        if log.contains(needle) {
            return log;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for {needle:?} in console log:\n{log}"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Sends one HTTP/1.1 request with `Connection: close` and reads the response.
fn request(port: u16, method: &str, path: &str) -> String {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).expect("connect");
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    write!(
        stream,
        "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n"
    )
    .expect("write request");
    let mut response = String::new();
    stream.read_to_string(&mut response).expect("read response");
    response
}

#[test]
fn dev_serve_prints_pocketbase_console_lines() {
    let dir = temp_dir("dev");
    let port = free_port();
    let log_path = dir.join("console.log");
    let log = fs::File::create(&log_path).expect("create console log");

    let child = Command::new(BIN)
        .args([
            "serve",
            "--dev",
            "--http",
            &format!("127.0.0.1:{port}"),
            "--dir",
            dir.to_str().expect("utf-8 temp dir"),
        ])
        .current_dir(&dir)
        // A file is not a TTY, so the printer must fall back to plain text.
        .env_remove("RUST_LOG")
        .env_remove("FERROBASE_LOG_FORMAT")
        .env("NO_COLOR", "1")
        .stdout(Stdio::null())
        .stderr(Stdio::from(log))
        .spawn()
        .expect("spawn ferrobase serve --dev");
    let _guard = ServerGuard(child);

    // 1. Startup info line + its data map line (`printLog` tree).
    let log = wait_for_line(&log_path, "INFO Server started");
    assert!(
        log.contains(&format!(
            "INFO Server started\n└─ map[address:127.0.0.1:{port}]"
        )),
        "unexpected startup console output:\n{log}"
    );

    // 2. A successful request is printed as just the info header line.
    let response = request(port, "GET", "/api/health");
    assert!(response.starts_with("HTTP/1.1 200"), "health: {response}");
    let log = wait_for_line(&log_path, "INFO GET /api/health");
    assert!(
        log.contains("INFO GET /api/health\n"),
        "missing request info line:\n{log}"
    );
    assert!(
        !log.contains("INFO GET /api/health\n└─"),
        "request success logs must not print the data map:\n{log}"
    );

    // 3. A failed request is printed as an error with the `└─` detail tree.
    let response = request(port, "GET", "/api/logs");
    assert!(
        response.starts_with("HTTP/1.1 401"),
        "unauthorized logs: {response}"
    );
    let log = wait_for_line(&log_path, "ERROR GET /api/logs");
    let error_section = log
        .split_once("ERROR GET /api/logs")
        .map(|(_, rest)| rest)
        .expect("error request log");
    assert!(
        error_section.starts_with('\n') && error_section.contains("\n└─ "),
        "failed request must print a `└─` error line:\n{log}"
    );

    // The remaining request data (`url`, `status`, ...) is never printed; the
    // tree only carries `error`/`details`, exactly like PocketBase.
    assert!(
        !error_section.contains("map[url:"),
        "request data map must not be printed:\n{log}"
    );
}
