//! Fresh-data-directory bootstrap parity with PocketBase.
//!
//! A fresh `serve` must leave the same observable files as Go: the `.notify`
//! directory created by the notify watcher and the `__pbinstaller@example.com`
//! placeholder superuser used by the dashboard installer. Creating a real
//! superuser afterwards must remove the placeholder again
//! (`core/record_model_superusers.go`).

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

const BIN: &str = env!("CARGO_BIN_EXE_ferrobase");
const INSTALLER_EMAIL: &str = "__pbinstaller@example.com";

fn temp_root(name: &str) -> PathBuf {
    std::env::temp_dir().join(format!(
        "ferrobase-cli-bootstrap-{name}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ))
}

fn run(cwd: &Path, args: &[&str]) -> Output {
    Command::new(BIN)
        .args(args)
        .current_dir(cwd)
        .output()
        .expect("spawn ferrobase")
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .expect("bind ephemeral port")
        .local_addr()
        .unwrap()
        .port()
}

fn wait_for_health(port: u16, child: &mut Child) -> String {
    let deadline = Instant::now() + Duration::from_secs(20);
    while Instant::now() < deadline {
        if let Some(status) = child.try_wait().ok().flatten() {
            panic!("server exited early: {status}");
        }
        if let Ok(mut stream) = TcpStream::connect(("127.0.0.1", port)) {
            // The port is bound before the router is wired, so the first
            // connections can be accepted and reset (`ECONNRESET`). A readiness
            // probe must read that as "not ready yet" and retry — unwrapping it
            // turned a startup race into a red CI run.
            let request =
                "GET /api/health HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n";
            let mut response = String::new();
            let served = stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .and_then(|()| stream.write_all(request.as_bytes()))
                .and_then(|()| stream.read_to_string(&mut response))
                .is_ok();
            if served && response.starts_with("HTTP/1.1 200") {
                return response;
            }
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    panic!("server did not become healthy");
}

fn stop(mut child: Child) {
    let _ = child.kill();
    let _ = child.wait();
}

fn db(data: &Path) -> rusqlite::Connection {
    rusqlite::Connection::open(data.join("data.db")).expect("open data.db")
}

#[test]
fn fresh_serve_creates_notify_dir_and_installer_superuser() {
    let root = temp_root("fresh");
    let cwd = root.join("cwd");
    // Data lives in its own directory so `<dataDir>/../pb_migrations` stays
    // absent during the test.
    let data = root.join("pb_data");
    std::fs::create_dir_all(&cwd).unwrap();

    let port = free_port();
    let mut server = Command::new(BIN)
        .args([
            "serve",
            "--http",
            &format!("127.0.0.1:{port}"),
            "--dir",
            data.to_str().unwrap(),
        ])
        .current_dir(&cwd)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn server");
    wait_for_health(port, &mut server);
    stop(server);

    // 1. `.notify/` is created on bootstrap and stays after shutdown.
    assert!(
        data.join(".notify").is_dir(),
        "fresh serve must create the .notify directory"
    );

    // 2. The installer placeholder exists with Go's field shapes.
    let conn = db(&data);
    let rows: Vec<(String, String, String, String, i64, i64)> = conn
        .prepare(
            "SELECT email, id, tokenKey, password, verified, emailVisibility
               FROM `_superusers` ORDER BY email",
        )
        .unwrap()
        .query_map([], |row| {
            Ok((
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get(4)?,
                row.get(5)?,
            ))
        })
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    assert_eq!(
        rows.len(),
        1,
        "fresh serve must create one installer row: {rows:?}"
    );
    let (email, id, token_key, password, verified, email_visibility) = &rows[0];
    assert_eq!(email, INSTALLER_EMAIL);
    assert_eq!(id.len(), 15, "Go's record id is 15 characters: {id:?}");
    assert!(
        id.chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit()),
        "Go's id alphabet is [a-z0-9]: {id:?}"
    );
    assert_eq!(
        token_key.len(),
        50,
        "Go's tokenKey is 50 characters: {token_key:?}"
    );
    assert!(
        token_key.chars().all(|c| c.is_ascii_alphanumeric()),
        "tokenKey must be alphanumeric: {token_key:?}"
    );
    assert!(
        password.starts_with("$2a$10$"),
        "password must be a bcrypt $2a$10$ hash: {password:?}"
    );
    assert_eq!(*verified, 1);
    assert_eq!(*email_visibility, 0);

    let (created, updated): (String, String) = conn
        .query_row(
            "SELECT created, updated FROM `_superusers` WHERE email = ?1",
            [INSTALLER_EMAIL],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(created, updated, "a new record has identical timestamps");
    drop(conn);

    // 3. Creating a real superuser deletes the placeholder (CLI path).
    let output = run(
        &cwd,
        &[
            "superuser",
            "create",
            "real@example.com",
            "pass12345",
            "--dir",
            data.to_str().unwrap(),
        ],
    );
    assert!(output.status.success(), "stderr: {}", stderr(&output));
    let conn = db(&data);
    let emails: Vec<String> = conn
        .prepare("SELECT email FROM `_superusers` ORDER BY email")
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    assert_eq!(emails, vec!["real@example.com".to_owned()]);

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn serve_does_not_create_installer_when_a_real_superuser_exists() {
    let root = temp_root("existing");
    let cwd = root.join("cwd");
    let data = root.join("pb_data");
    std::fs::create_dir_all(&cwd).unwrap();

    let output = run(
        &cwd,
        &[
            "superuser",
            "create",
            "owner@example.com",
            "pass12345",
            "--dir",
            data.to_str().unwrap(),
        ],
    );
    assert!(output.status.success(), "stderr: {}", stderr(&output));

    let port = free_port();
    let mut server = Command::new(BIN)
        .args([
            "serve",
            "--http",
            &format!("127.0.0.1:{port}"),
            "--dir",
            data.to_str().unwrap(),
        ])
        .current_dir(&cwd)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn server");
    wait_for_health(port, &mut server);
    stop(server);

    let conn = db(&data);
    let emails: Vec<String> = conn
        .prepare("SELECT email FROM `_superusers` ORDER BY email")
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    assert_eq!(
        emails,
        vec!["owner@example.com".to_owned()],
        "the installer placeholder must not be created when a real superuser exists"
    );

    let _ = std::fs::remove_dir_all(&root);
}
