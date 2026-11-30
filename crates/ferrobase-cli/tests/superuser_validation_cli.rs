//! End-to-end tests for PocketBase-compatible `superuser` validation.
//!
//! The Go oracle's messages and exit codes were captured live from
//! `pocketbase-go v0.42.3`:
//!
//! ```text
//! create invalid email : missing or invalid email address                  (exit 1)
//! create short password: failed to create new superuser account: password: Must be at least 8 character(s). (exit 1)
//! create duplicate     : failed to create new superuser account: email: Value must be unique. (exit 1)
//! delete last account  : failed to delete superuser "x": You can't delete the only existing superuser. (exit 1)
//! delete missing       : superuser "x" is missing or already deleted       (exit 0)
//! ips invalid          : superuserIPs: (0: invalid IP or CIDR subnet; ...). (exit 1)
//! ```

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

const BIN: &str = env!("CARGO_BIN_EXE_ferrobase");

fn temp_dir(name: &str) -> PathBuf {
    std::env::temp_dir().join(format!(
        "ferrobase-cli-su-validation-{name}-{}-{}",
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

fn db(data: &Path) -> rusqlite::Connection {
    rusqlite::Connection::open(data.join("data.db")).expect("open data.db")
}

fn superuser_count(data: &Path) -> i64 {
    db(data)
        .query_row("SELECT COUNT(*) FROM `_superusers`", [], |row| row.get(0))
        .expect("count superusers")
}

fn settings_json(data: &Path) -> serde_json::Value {
    let raw: Vec<u8> = db(data)
        .query_row(
            "SELECT value FROM `_params` WHERE id = 'settings'",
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
    serde_json::from_slice(&raw).expect("plain settings json")
}

#[test]
fn create_rejects_invalid_email_and_out_of_range_passwords() {
    let dir = temp_dir("create-invalid");
    let data = dir.join("pb_data");
    let data_arg = dir_string(&data);

    for email in ["", "notanemail", "a@b", "@example.com"] {
        let output = run(&[
            "superuser",
            "create",
            email,
            "pass12345",
            "--dir",
            &data_arg,
        ]);
        assert!(!output.status.success(), "email {email:?} must be rejected");
        assert!(
            stderr(&output).contains("missing or invalid email address"),
            "email {email:?} stderr: {}",
            stderr(&output)
        );
    }

    let cases = [
        (String::new(), "password: cannot be blank."),
        (
            "1234567".to_owned(),
            "password: Must be at least 8 character(s).",
        ),
        (
            "a".repeat(72),
            "password: Must be less than 71 character(s).",
        ),
    ];
    for (password, expected) in &cases {
        let output = run(&[
            "superuser",
            "create",
            "a@x.com",
            password,
            "--dir",
            &data_arg,
        ]);
        assert!(
            !output.status.success(),
            "password {password:?} must be rejected"
        );
        let expected = format!("failed to create new superuser account: {expected}");
        assert!(
            stderr(&output).contains(&expected),
            "password {password:?} stderr: {}",
            stderr(&output)
        );
    }

    // Nothing was persisted by any rejected invocation.
    assert!(!data.join("data.db").exists() || superuser_count(&data) == 0);

    // The boundaries Go accepts: 8 and 71 Unicode code points.
    let accepted = [
        "12345678".to_owned(),
        "a".repeat(71),
        "密码密码密码密码".to_owned(),
    ];
    for (index, password) in accepted.iter().enumerate() {
        let email = format!("ok{index}@x.com");
        let output = run(&["superuser", "create", &email, password, "--dir", &data_arg]);
        assert!(
            output.status.success(),
            "password of {} chars: {}",
            password.chars().count(),
            stderr(&output)
        );
    }

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn create_and_duplicate_use_go_wording() {
    let dir = temp_dir("create-wording");
    let data = dir.join("pb_data");
    let data_arg = dir_string(&data);

    let output = run(&[
        "superuser",
        "create",
        "a@x.com",
        "pass12345",
        "--dir",
        &data_arg,
    ]);
    assert!(output.status.success(), "stderr: {}", stderr(&output));
    assert_eq!(
        stdout(&output),
        "Successfully created new superuser \"a@x.com\"!\n"
    );

    let output = run(&[
        "superuser",
        "create",
        "a@x.com",
        "pass12345",
        "--dir",
        &data_arg,
    ]);
    assert!(!output.status.success());
    assert!(
        stderr(&output)
            .contains("failed to create new superuser account: email: Value must be unique."),
        "stderr: {}",
        stderr(&output)
    );
    assert_eq!(superuser_count(&data), 1);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn update_checks_existence_first_then_password_and_uses_go_wording() {
    let dir = temp_dir("update");
    let data = dir.join("pb_data");
    let data_arg = dir_string(&data);

    // Missing account wins over the invalid password, like Go.
    let output = run(&[
        "superuser",
        "update",
        "nope@x.com",
        "123",
        "--dir",
        &data_arg,
    ]);
    assert!(!output.status.success());
    assert!(
        stderr(&output).contains("superuser with email \"nope@x.com\" doesn't exist"),
        "stderr: {}",
        stderr(&output)
    );

    let output = run(&[
        "superuser",
        "update",
        "bad-email",
        "pass12345",
        "--dir",
        &data_arg,
    ]);
    assert!(!output.status.success());
    assert!(
        stderr(&output).contains("missing or invalid email address"),
        "stderr: {}",
        stderr(&output)
    );

    let output = run(&[
        "superuser",
        "create",
        "a@x.com",
        "pass12345",
        "--dir",
        &data_arg,
    ]);
    assert!(output.status.success(), "stderr: {}", stderr(&output));

    let output = run(&[
        "superuser",
        "update",
        "a@x.com",
        "short",
        "--dir",
        &data_arg,
    ]);
    assert!(!output.status.success());
    assert!(
        stderr(&output).contains(
            "failed to change superuser \"a@x.com\" password: password: Must be at least 8 character(s)."
        ),
        "stderr: {}",
        stderr(&output)
    );

    let output = run(&[
        "superuser",
        "update",
        "a@x.com",
        "newpass123",
        "--dir",
        &data_arg,
    ]);
    assert!(output.status.success(), "stderr: {}", stderr(&output));
    assert_eq!(
        stdout(&output),
        "Successfully changed superuser \"a@x.com\" password!\n"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn upsert_creates_updates_and_uses_go_wording() {
    let dir = temp_dir("upsert");
    let data = dir.join("pb_data");
    let data_arg = dir_string(&data);

    let output = run(&[
        "superuser",
        "upsert",
        "a@x.com",
        "pass12345",
        "--dir",
        &data_arg,
    ]);
    assert!(output.status.success(), "stderr: {}", stderr(&output));
    assert_eq!(
        stdout(&output),
        "Successfully saved superuser \"a@x.com\"!\n"
    );
    assert_eq!(superuser_count(&data), 1);

    let output = run(&[
        "superuser",
        "upsert",
        "a@x.com",
        "otherpass1",
        "--dir",
        &data_arg,
    ]);
    assert!(output.status.success(), "stderr: {}", stderr(&output));
    assert_eq!(superuser_count(&data), 1);

    let output = run(&["superuser", "upsert", "b@x.com", "123", "--dir", &data_arg]);
    assert!(!output.status.success());
    assert!(
        stderr(&output).contains(
            "failed to upsert superuser account: password: Must be at least 8 character(s)."
        ),
        "stderr: {}",
        stderr(&output)
    );
    assert_eq!(superuser_count(&data), 1);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn delete_missing_exits_zero_and_last_superuser_is_protected() {
    let dir = temp_dir("delete");
    let data = dir.join("pb_data");
    let data_arg = dir_string(&data);

    // Go treats a missing account as success (yellow notice, exit 0).
    let output = run(&["superuser", "delete", "nope@x.com", "--dir", &data_arg]);
    assert!(output.status.success(), "stderr: {}", stderr(&output));
    assert_eq!(
        stdout(&output),
        "superuser \"nope@x.com\" is missing or already deleted\n"
    );

    let output = run(&["superuser", "delete", "not-an-email", "--dir", &data_arg]);
    assert!(!output.status.success());
    assert!(
        stderr(&output).contains("invalid or missing email address"),
        "stderr: {}",
        stderr(&output)
    );

    let output = run(&[
        "superuser",
        "create",
        "only@x.com",
        "pass12345",
        "--dir",
        &data_arg,
    ]);
    assert!(output.status.success(), "stderr: {}", stderr(&output));

    let output = run(&["superuser", "delete", "only@x.com", "--dir", &data_arg]);
    assert!(!output.status.success());
    assert!(
        stderr(&output).contains(
            "failed to delete superuser \"only@x.com\": You can't delete the only existing superuser."
        ),
        "stderr: {}",
        stderr(&output)
    );
    assert_eq!(superuser_count(&data), 1);

    let output = run(&[
        "superuser",
        "create",
        "second@x.com",
        "pass12345",
        "--dir",
        &data_arg,
    ]);
    assert!(output.status.success(), "stderr: {}", stderr(&output));

    let output = run(&["superuser", "delete", "only@x.com", "--dir", &data_arg]);
    assert!(output.status.success(), "stderr: {}", stderr(&output));
    assert_eq!(
        stdout(&output),
        "Successfully deleted superuser \"only@x.com\"!\n"
    );
    assert_eq!(superuser_count(&data), 1);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn ips_invalid_values_use_go_validation_errors_and_are_not_stored() {
    let dir = temp_dir("ips-invalid");
    let data = dir.join("pb_data");
    let data_arg = dir_string(&data);

    // Bootstrap the data dir and settings first.
    let output = run(&["superuser", "ips", "127.0.0.1", "--dir", &data_arg]);
    assert!(output.status.success(), "stderr: {}", stderr(&output));
    assert_eq!(
        settings_json(&data)["superuserIPs"],
        serde_json::json!(["127.0.0.1"])
    );

    let output = run(&[
        "superuser",
        "ips",
        "999.999.999.999",
        "notanip",
        "--dir",
        &data_arg,
    ]);
    assert!(!output.status.success());
    assert!(
        stderr(&output).contains(
            "superuserIPs: (0: invalid IP or CIDR subnet; 1: invalid IP or CIDR subnet.)."
        ),
        "stderr: {}",
        stderr(&output)
    );
    // The rejected save must not modify the stored whitelist.
    assert_eq!(
        settings_json(&data)["superuserIPs"],
        serde_json::json!(["127.0.0.1"])
    );

    // Go's `validation.Required` rejects an explicitly empty entry.
    let output = run(&["superuser", "ips", "", "--dir", &data_arg]);
    assert!(!output.status.success());
    assert!(
        stderr(&output).contains("superuserIPs: (0: cannot be blank.)."),
        "stderr: {}",
        stderr(&output)
    );

    // A valid CIDR still works after the rejected attempts.
    let output = run(&["superuser", "ips", "10.0.0.0/8", "::1", "--dir", &data_arg]);
    assert!(output.status.success(), "stderr: {}", stderr(&output));
    assert_eq!(
        settings_json(&data)["superuserIPs"],
        serde_json::json!(["10.0.0.0/8", "::1"])
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn otp_uses_go_email_and_existence_messages() {
    let dir = temp_dir("otp");
    let data = dir.join("pb_data");
    let data_arg = dir_string(&data);

    let output = run(&["superuser", "otp", "not-an-email", "--dir", &data_arg]);
    assert!(!output.status.success());
    assert!(
        stderr(&output).contains("invalid or missing email address"),
        "stderr: {}",
        stderr(&output)
    );

    let output = run(&["superuser", "otp", "missing@x.com", "--dir", &data_arg]);
    assert!(!output.status.success());
    assert!(
        stderr(&output).contains("superuser with email \"missing@x.com\" doesn't exist"),
        "stderr: {}",
        stderr(&output)
    );

    let _ = std::fs::remove_dir_all(&dir);
}
