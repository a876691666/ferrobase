//! End-to-end tests for `ferrobase superuser ips|otp`.
//!
//! Every test boots the real binary against an isolated temporary data
//! directory, so the persisted `_params`/`_otps` rows and the exact stdout /
//! stderr wording are exercised like a user invocation.

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

const BIN: &str = env!("CARGO_BIN_EXE_ferrobase");

fn temp_dir(name: &str) -> PathBuf {
    std::env::temp_dir().join(format!(
        "ferrobase-cli-superuser-it-{name}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ))
}

fn run(args: &[&str]) -> Output {
    Command::new(BIN)
        .args(args)
        .current_dir(std::env::temp_dir())
        .output()
        .expect("spawn ferrobase")
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

fn dir_string(dir: &Path) -> String {
    dir.to_str().expect("utf-8 temp path").to_owned()
}

fn create_superuser(data: &str, email: &str) {
    let output = run(&["superuser", "create", email, "secret123", "--dir", data]);
    assert!(output.status.success(), "stderr: {}", stderr(&output));
}

fn db(data: &Path) -> rusqlite::Connection {
    rusqlite::Connection::open(data.join("data.db")).expect("open data.db")
}

fn read_settings(data: &Path) -> Value {
    let raw: Vec<u8> = db(data)
        .query_row(
            "SELECT value FROM _params WHERE id = 'settings'",
            [],
            |row| {
                use rusqlite::types::ValueRef;
                Ok(match row.get_ref(0).expect("settings value") {
                    ValueRef::Text(value) | ValueRef::Blob(value) => value.to_vec(),
                    other => panic!("unexpected settings value type: {other:?}"),
                })
            },
        )
        .expect("settings row");
    serde_json::from_slice(&raw).expect("valid settings json")
}

fn enable_superuser_otp(data: &Path) {
    let conn = db(data);
    let raw: String = conn
        .query_row(
            "SELECT options FROM `_collections` WHERE name = '_superusers'",
            [],
            |row| row.get(0),
        )
        .expect("_superusers row");
    let mut options: Value = serde_json::from_str(&raw).expect("valid options json");
    options["otp"]["enabled"] = json!(true);
    let updated = conn
        .execute(
            "UPDATE `_collections` SET options = ?1 WHERE name = '_superusers'",
            [options.to_string()],
        )
        .expect("enable otp");
    assert_eq!(updated, 1);
}

fn superuser_id(data: &Path, email: &str) -> String {
    db(data)
        .query_row(
            "SELECT id FROM `_superusers` WHERE email = ?1",
            [email],
            |row| row.get(0),
        )
        .expect("superuser id")
}

fn otp_count(data: &Path) -> i64 {
    db(data)
        .query_row("SELECT COUNT(*) FROM `_otps`", [], |row| row.get(0))
        .expect("otp count")
}

fn token_key(data: &Path, email: &str) -> String {
    db(data)
        .query_row(
            "SELECT tokenKey FROM `_superusers` WHERE email = ?1",
            [email],
            |row| row.get(0),
        )
        .expect("token key")
}

fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .expect("bind ephemeral port")
        .local_addr()
        .unwrap()
        .port()
}

fn http_request(port: u16, raw: &str) -> String {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).expect("connect server");
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    stream.write_all(raw.as_bytes()).unwrap();
    let mut response = String::new();
    stream.read_to_string(&mut response).unwrap();
    response
}

fn wait_for_health(port: u16, child: &mut Child) {
    let deadline = Instant::now() + Duration::from_secs(15);
    while Instant::now() < deadline {
        if let Some(status) = child.try_wait().ok().flatten() {
            panic!("server exited early: {status}");
        }
        if TcpStream::connect(("127.0.0.1", port)).is_ok() {
            let response = http_request(
                port,
                "GET /api/health HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n",
            );
            if response.starts_with("HTTP/1.1 200") {
                return;
            }
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    panic!("server did not become healthy");
}

fn response_json(response: &str) -> Value {
    let (_, body) = response
        .split_once("\r\n\r\n")
        .unwrap_or_else(|| panic!("no HTTP body in {response}"));
    serde_json::from_str(body).unwrap_or_else(|error| panic!("invalid JSON body {body:?}: {error}"))
}

fn login(port: u16, email: &str, password: &str) -> String {
    let body = json!({"identity": email, "password": password}).to_string();
    let response = http_request(
        port,
        &format!(
            "POST /api/collections/_superusers/auth-with-password HTTP/1.1\r\n\
             Host: 127.0.0.1\r\n\
             Content-Type: application/json\r\n\
             Content-Length: {}\r\n\
             Connection: close\r\n\r\n{}",
            body.len(),
            body
        ),
    );
    assert!(
        response.starts_with("HTTP/1.1 200"),
        "login failed: {response}"
    );
    response_json(&response)["token"]
        .as_str()
        .expect("auth token")
        .to_owned()
}

fn status_with_token(port: u16, path: &str, token: &str) -> String {
    let response = http_request(
        port,
        &format!(
            "GET {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: {token}\r\nConnection: close\r\n\r\n"
        ),
    );
    response.split("\r\n").next().unwrap_or_default().to_owned()
}

fn stop(mut child: Child) {
    let _ = child.kill();
    let _ = child.wait();
}

#[test]
fn ips_sets_exact_values_and_clears() {
    let dir = temp_dir("ips");
    let data = dir.join("pb_data");
    let data_arg = dir_string(&data);

    let output = run(&[
        "superuser",
        "ips",
        "127.0.0.1",
        "10.0.0.0/24",
        "--dir",
        &data_arg,
    ]);
    assert!(output.status.success(), "stderr: {}", stderr(&output));
    assert_eq!(
        stdout(&output),
        "Successfully updated SuperuserIPs setting:\n├─ 127.0.0.1\n└─ 10.0.0.0/24\n"
    );
    assert_eq!(
        read_settings(&data)["superuserIPs"],
        json!(["127.0.0.1", "10.0.0.0/24"])
    );

    // No arguments clears the whitelist (empty array, not null).
    let output = run(&["superuser", "ips", "--dir", &data_arg]);
    assert!(output.status.success(), "stderr: {}", stderr(&output));
    assert_eq!(
        stdout(&output),
        "Successfully cleared SuperuserIPs setting!\n"
    );
    assert_eq!(read_settings(&data)["superuserIPs"], json!([]));

    // The other settings survive the update, like Go's settings save.
    assert_eq!(read_settings(&data)["meta"]["appName"], json!("Acme"));

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn otp_requires_the_superuser_collection_flag() {
    let dir = temp_dir("otp-disabled");
    let data = dir.join("pb_data");
    let data_arg = dir_string(&data);
    create_superuser(&data_arg, "admin@example.com");

    let output = run(&["superuser", "otp", "admin@example.com", "--dir", &data_arg]);
    assert!(!output.status.success());
    assert!(
        stderr(&output).contains("OTP auth is not enabled for the _superusers collection"),
        "stderr: {}",
        stderr(&output)
    );
    assert_eq!(otp_count(&data), 0);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn otp_creates_a_hashed_numeric_code_for_the_superuser() {
    let dir = temp_dir("otp");
    let data = dir.join("pb_data");
    let data_arg = dir_string(&data);
    let email = "admin@example.com";
    create_superuser(&data_arg, email);
    enable_superuser_otp(&data);

    let output = run(&["superuser", "otp", email, "--dir", &data_arg]);
    assert!(output.status.success(), "stderr: {}", stderr(&output));

    let text = stdout(&output);
    let mut lines = text.lines();
    assert_eq!(
        lines.next(),
        Some(format!("Successfully created OTP for superuser \"{email}\":").as_str())
    );
    let id_line = lines.next().expect("id line");
    let pass_line = lines.next().expect("pass line");
    assert_eq!(lines.next(), Some("└─ Valid: 180s"));
    // Go prints `\n\n` after the validity duration: one blank line remains.
    assert_eq!(lines.next(), Some(""));
    assert_eq!(lines.next(), None);

    let otp_id = id_line
        .strip_prefix("├─ Id:    ")
        .expect("id output prefix");
    let pass = pass_line
        .strip_prefix("├─ Pass:  ")
        .expect("pass output prefix");
    assert_eq!(otp_id.len(), 15);
    assert!(
        otp_id
            .chars()
            .all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit())
    );
    assert_eq!(pass.len(), 8);
    assert!(pass.chars().all(|ch| ch.is_ascii_digit()));

    let conn = db(&data);
    let (stored_id, collection_ref, record_ref, password): (String, String, String, String) = conn
        .query_row(
            "SELECT id, collectionRef, recordRef, password FROM `_otps`",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .expect("otp row");
    drop(conn);

    assert_eq!(stored_id, otp_id);
    assert_eq!(record_ref, superuser_id(&data, email));
    let superusers_id: String = db(&data)
        .query_row(
            "SELECT id FROM `_collections` WHERE name = '_superusers'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(collection_ref, superusers_id);
    assert_ne!(password, pass, "the plain code must not be persisted");
    assert!(password.starts_with("$2"), "bcrypt hash expected");
    assert!(ferrobase_auth::otp::verify_otp(pass, &password));
    assert_eq!(otp_count(&data), 1);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn otp_rejects_missing_email_superuser_and_invalid_email() {
    let dir = temp_dir("otp-errors");
    let data = dir.join("pb_data");
    let data_arg = dir_string(&data);
    create_superuser(&data_arg, "admin@example.com");

    let output = run(&["superuser", "otp", "--dir", &data_arg]);
    assert!(!output.status.success());
    assert!(
        stderr(&output).contains("invalid or missing email address"),
        "stderr: {}",
        stderr(&output)
    );

    let output = run(&["superuser", "otp", "not-an-email", "--dir", &data_arg]);
    assert!(!output.status.success());
    assert!(
        stderr(&output).contains("invalid or missing email address"),
        "stderr: {}",
        stderr(&output)
    );

    // Lookup happens before the OTP-enabled check, exactly like Go, so a
    // missing superuser is reported even when the collection flag is off.
    let output = run(&[
        "superuser",
        "otp",
        "missing@example.com",
        "--dir",
        &data_arg,
    ]);
    assert!(!output.status.success());
    assert!(
        stderr(&output).contains("superuser with email \"missing@example.com\" doesn't exist"),
        "stderr: {}",
        stderr(&output)
    );

    assert_eq!(otp_count(&data), 0);

    let _ = std::fs::remove_dir_all(&dir);
}

/// Findings F3/F4: `superuser update`/`upsert` used a raw UPDATE that kept the
/// old `tokenKey` (so a previously issued JWT stayed valid) and left pending
/// `_otps` rows behind. Both commands must rotate the key, delete the OTPs and
/// make the old JWT fail with 401 against a live server.
#[test]
fn update_and_upsert_rotate_token_key_and_delete_otps_old_jwt_gets_401() {
    let dir = temp_dir("update-rotation");
    let data = dir.join("pb_data");
    let data_arg = dir_string(&data);
    let email = "rotation@example.com";
    let password = "secret123";
    create_superuser(&data_arg, email);
    enable_superuser_otp(&data);
    let initial_key = token_key(&data, email);
    assert!(!initial_key.is_empty());

    let port = free_port();
    let mut child = Command::new(BIN)
        .args([
            "serve",
            "--http",
            &format!("127.0.0.1:{port}"),
            "--dir",
            &data_arg,
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn server");
    wait_for_health(port, &mut child);

    // A pending OTP exists before the password change.
    let output = run(&["superuser", "otp", email, "--dir", &data_arg]);
    assert!(output.status.success(), "stderr: {}", stderr(&output));
    assert_eq!(otp_count(&data), 1);

    let old_token = login(port, email, password);
    assert!(
        status_with_token(port, "/api/collections", &old_token).starts_with("HTTP/1.1 200"),
        "the freshly issued token must work"
    );

    // `update` rotates tokenKey and clears the pending OTPs.
    let output = run(&[
        "superuser",
        "update",
        email,
        "newsecret456",
        "--dir",
        &data_arg,
    ]);
    assert!(output.status.success(), "stderr: {}", stderr(&output));
    let key_after_update = token_key(&data, email);
    assert_ne!(
        key_after_update, initial_key,
        "`superuser update` must rotate tokenKey"
    );
    assert_eq!(
        otp_count(&data),
        0,
        "`superuser update` must delete the record's pending OTPs"
    );
    assert!(
        status_with_token(port, "/api/collections", &old_token).starts_with("HTTP/1.1 401"),
        "the JWT issued before `superuser update` must be rejected with 401"
    );

    // `upsert` on an existing account must do the same.
    let token_after_update = login(port, email, "newsecret456");
    let output = run(&["superuser", "otp", email, "--dir", &data_arg]);
    assert!(output.status.success(), "stderr: {}", stderr(&output));
    assert_eq!(otp_count(&data), 1);

    let output = run(&[
        "superuser",
        "upsert",
        email,
        "newsecret789",
        "--dir",
        &data_arg,
    ]);
    assert!(output.status.success(), "stderr: {}", stderr(&output));
    let key_after_upsert = token_key(&data, email);
    assert_ne!(
        key_after_upsert, key_after_update,
        "`superuser upsert` must rotate tokenKey for an existing account"
    );
    assert_eq!(
        otp_count(&data),
        0,
        "`superuser upsert` must delete the record's pending OTPs"
    );
    assert!(
        status_with_token(port, "/api/collections", &token_after_update)
            .starts_with("HTTP/1.1 401"),
        "the JWT issued before `superuser upsert` must be rejected with 401"
    );

    // The new password works after both changes.
    assert!(
        status_with_token(
            port,
            "/api/collections",
            &login(port, email, "newsecret789")
        )
        .starts_with("HTTP/1.1 200")
    );

    stop(child);
    let _ = std::fs::remove_dir_all(&dir);
}

/// Finding I8: the OTP cleanup must scope by `(collectionRef, recordRef)`, like
/// Go's `DeleteAllOTPsByRecord`. Filtering only `recordRef` deletes an OTP that
/// belongs to a different auth collection but happens to share the record id.
#[test]
fn update_password_only_deletes_otps_for_the_superuser_collection() {
    let dir = temp_dir("otp-collection-scope");
    let data = dir.join("pb_data");
    let data_arg = dir_string(&data);
    let email = "scoped@example.com";
    create_superuser(&data_arg, email);
    enable_superuser_otp(&data);

    let superuser_id = superuser_id(&data, email);
    let conn = db(&data);
    let users_collection: String = conn
        .query_row(
            "SELECT id FROM `_collections` WHERE name = 'users'",
            [],
            |row| row.get(0),
        )
        .expect("users collection id");
    // A foreign-collection OTP that reuses the superuser's record id.
    conn.execute(
        "INSERT INTO `_otps`
            (id, collectionRef, recordRef, password, sentTo, created, updated)
         VALUES ('foreignotp00001', ?1, ?2, 'hash', 'other@example.com',
                 '2024-01-01 00:00:00.000Z', '2024-01-01 00:00:00.000Z')",
        rusqlite::params![users_collection, superuser_id],
    )
    .expect("insert foreign otp");
    drop(conn);

    // A real superuser OTP exists alongside the foreign row.
    let output = run(&["superuser", "otp", email, "--dir", &data_arg]);
    assert!(output.status.success(), "stderr: {}", stderr(&output));
    assert_eq!(otp_count(&data), 2);

    let output = run(&[
        "superuser",
        "update",
        email,
        "brandnew789",
        "--dir",
        &data_arg,
    ]);
    assert!(output.status.success(), "stderr: {}", stderr(&output));

    let conn = db(&data);
    let rows: Vec<(String, String)> = conn
        .prepare("SELECT collectionRef, recordRef FROM `_otps` ORDER BY id")
        .expect("prepare otps")
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
        .expect("query otps")
        .collect::<Result<_, _>>()
        .expect("otp rows");
    assert_eq!(
        rows,
        vec![(users_collection, superuser_id)],
        "only the superuser collection's OTP may be deleted"
    );

    let _ = std::fs::remove_dir_all(&dir);
}
