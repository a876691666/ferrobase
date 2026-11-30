//! End-to-end tests for `ferrobase superuser ips|otp`.
//!
//! Every test boots the real binary against an isolated temporary data
//! directory, so the persisted `_params`/`_otps` rows and the exact stdout /
//! stderr wording are exercised like a user invocation.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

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
    let raw: String = db(data)
        .query_row(
            "SELECT value FROM _params WHERE id = 'settings'",
            [],
            |row| row.get(0),
        )
        .expect("settings row");
    serde_json::from_str(&raw).expect("valid settings json")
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
