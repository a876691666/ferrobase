//! End-to-end tests for `--encryptionEnv` settings encryption.
//!
//! Each test spawns the real binary with a controlled child environment, so the
//! flag -> `Config` -> bootstrap -> `_params` pipeline is exercised end to end
//! without mutating this test process's environment.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

const BIN: &str = env!("CARGO_BIN_EXE_ferrobase");
const KEY: &str = "0123456789abcdef0123456789abcdef";
const ENV_NAME: &str = "FERROBASE_IT_SETTINGS_KEY";

fn temp_dir(name: &str) -> PathBuf {
    std::env::temp_dir().join(format!(
        "ferrobase-cli-enc-{name}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ))
}

fn run(args: &[&str], encryption_key: Option<&str>) -> Output {
    let mut command = Command::new(BIN);
    command.args(args).current_dir(std::env::temp_dir());

    match encryption_key {
        Some(key) => {
            command.env(ENV_NAME, key);
        }
        None => {
            command.env_remove(ENV_NAME);
        }
    }

    command.output().expect("spawn ferrobase")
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

fn settings_value(data_dir: &Path) -> String {
    let conn = rusqlite::Connection::open(data_dir.join("data.db")).unwrap();
    let raw: Vec<u8> = conn
        .query_row(
            "SELECT value FROM `_params` WHERE id = 'settings'",
            [],
            |row| {
                use rusqlite::types::ValueRef;
                Ok(match row.get_ref(0)? {
                    ValueRef::Text(value) | ValueRef::Blob(value) => value.to_vec(),
                    other => panic!("unexpected settings value type: {other:?}"),
                })
            },
        )
        .unwrap();
    String::from_utf8(raw).unwrap()
}

fn create_superuser(data_dir: &str, email: &str, key: Option<&str>) -> Output {
    run(
        &[
            "--encryptionEnv",
            ENV_NAME,
            "superuser",
            "create",
            email,
            "secret123",
            "--dir",
            data_dir,
        ],
        key,
    )
}

#[test]
fn aes_128_and_192_keys_are_accepted_like_go() {
    // Go's `security.Encrypt` passes the key straight to `aes.NewCipher`, so
    // 16- and 24-byte keys are valid AES-128/AES-192 keys. PocketBase
    // deployments with such keys must keep booting after a binary swap.
    for key in ["0123456789abcdef", "0123456789abcdef01234567"] {
        let dir = temp_dir(&format!("aes-{}", key.len()));
        let data = dir_string(&dir.join("pb_data"));

        let first = create_superuser(&data, "a@b.co", Some(key));
        assert!(
            first.status.success(),
            "key={key} stderr: {}",
            stderr(&first)
        );

        let stored = settings_value(Path::new(&data));
        assert!(
            !stored.starts_with('{'),
            "settings must be encrypted with a {}-byte key",
            key.len()
        );
        let plaintext = ferrobase_core::crypto::decrypt(&stored, key).expect("decrypt settings");
        let json = String::from_utf8(plaintext).unwrap();
        assert!(json.contains(r#""appName":"Acme""#), "decrypted: {json}");

        // A second invocation must load the Go-compatible encrypted row.
        let second = create_superuser(&data, "b@b.co", Some(key));
        assert!(
            second.status.success(),
            "key={key} stderr: {}",
            stderr(&second)
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[test]
fn invalid_key_lengths_report_go_crypto_error() {
    let dir = temp_dir("bad-key-length");
    let data = dir_string(&dir.join("pb_data"));

    let output = create_superuser(&data, "a@b.co", Some("0123456789abcde"));
    assert!(!output.status.success());
    assert!(
        stderr(&output).contains("crypto/aes: invalid key size 15"),
        "stderr: {}",
        stderr(&output)
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn encrypted_settings_are_written_and_decrypt_with_go_format() {
    let dir = temp_dir("roundtrip");
    let data = dir_string(&dir.join("pb_data"));

    let first = create_superuser(&data, "a@b.co", Some(KEY));
    assert!(first.status.success(), "stderr: {}", stderr(&first));
    assert!(
        stdout(&first).contains(r#"Successfully created new superuser "a@b.co"!"#),
        "stdout: {}",
        stdout(&first)
    );

    let stored = settings_value(Path::new(&data));
    assert!(
        !stored.starts_with('{'),
        "settings must be encrypted, got plain JSON: {stored}"
    );

    // The stored value is Go-compatible: AES-256-GCM with a 12-byte nonce and
    // standard padded base64, decryptable back to the settings JSON.
    let plaintext = ferrobase_core::crypto::decrypt(&stored, KEY).expect("decrypt settings");
    let json = String::from_utf8(plaintext).unwrap();
    assert!(json.contains(r#""appName":"Acme""#), "decrypted: {json}");

    // A second invocation with the same key must load the existing row.
    let second = create_superuser(&data, "b@b.co", Some(KEY));
    assert!(second.status.success(), "stderr: {}", stderr(&second));

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn missing_key_reports_pocketbase_error_message() {
    let dir = temp_dir("missing-key");
    let data = dir_string(&dir.join("pb_data"));

    let first = create_superuser(&data, "a@b.co", Some(KEY));
    assert!(first.status.success(), "stderr: {}", stderr(&first));

    // Flag present but the environment variable is empty/unset.
    let second = create_superuser(&data, "b@b.co", Some(""));
    assert!(!second.status.success());
    let message = format!(r#"invalid settings db data or missing encryption key "{ENV_NAME}""#);
    assert!(
        stderr(&second).contains(&message),
        "stderr: {}",
        stderr(&second)
    );

    // Without the flag Go reports an empty quoted variable name.
    let third = run(
        &["superuser", "create", "b@b.co", "secret123", "--dir", &data],
        None,
    );
    assert!(!third.status.success());
    let message = "invalid settings db data or missing encryption key \"\"";
    assert!(
        stderr(&third).contains(message),
        "stderr: {}",
        stderr(&third)
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn wrong_key_is_rejected() {
    let dir = temp_dir("wrong-key");
    let data = dir_string(&dir.join("pb_data"));

    let first = create_superuser(&data, "a@b.co", Some(KEY));
    assert!(first.status.success(), "stderr: {}", stderr(&first));

    let second = create_superuser(&data, "b@b.co", Some("0123456789abcdef0123456789abcdee"));
    assert!(!second.status.success());
    assert!(
        stderr(&second).contains("wrong encryption key"),
        "stderr: {}",
        stderr(&second)
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn plain_database_still_loads_when_flag_is_added() {
    let dir = temp_dir("plain");
    let data = dir_string(&dir.join("pb_data"));

    // Create an unencrypted database (no --encryptionEnv, no env var).
    let plain = run(
        &["superuser", "create", "a@b.co", "secret123", "--dir", &data],
        None,
    );
    assert!(plain.status.success(), "stderr: {}", stderr(&plain));
    assert!(settings_value(Path::new(&data)).starts_with('{'));

    // Adding the flag without a key must still read the plain row (Go tries
    // plain JSON first).
    let with_flag = create_superuser(&data, "b@b.co", None);
    assert!(with_flag.status.success(), "stderr: {}", stderr(&with_flag));

    let _ = std::fs::remove_dir_all(&dir);
}
