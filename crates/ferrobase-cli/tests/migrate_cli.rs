//! End-to-end tests for `ferrobase migrate ...`.
//!
//! Each test runs the real binary against a unique temporary data directory so
//! output, exit codes and `_migrations` bookkeeping are exercised exactly like
//! a user invocation.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

const BIN: &str = env!("CARGO_BIN_EXE_ferrobase");

fn temp_dir(name: &str) -> PathBuf {
    std::env::temp_dir().join(format!(
        "ferrobase-cli-it-{name}-{}-{}",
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

#[test]
fn up_is_idempotent_and_history_starts_empty() {
    let dir = temp_dir("up");
    let data = dir_string(&dir.join("pb_data"));

    let first = run(&["migrate", "up", "--dir", &data]);
    assert!(first.status.success(), "stderr: {}", stderr(&first));
    assert_eq!(stdout(&first), "No new migrations to apply.\n");

    // Running up again must not fail, duplicate history or recreate the app.
    let second = run(&["migrate", "up", "--dir", &data]);
    assert!(second.status.success(), "stderr: {}", stderr(&second));
    assert_eq!(stdout(&second), "No new migrations to apply.\n");
    assert!(dir.join("pb_data/data.db").exists());

    // `up` leaves a usable Ferrobase app behind: the six bootstrap collections
    // exist even before the first `serve`.
    let conn = rusqlite::Connection::open(dir.join("pb_data/data.db")).unwrap();
    let collections: i64 = conn
        .query_row("SELECT COUNT(*) FROM _collections", [], |row| row.get(0))
        .unwrap();
    assert_eq!(collections, 6);
    drop(conn);

    let history = run(&["migrate", "history", "--dir", &data]);
    assert!(history.status.success(), "stderr: {}", stderr(&history));
    assert_eq!(stdout(&history), "No migrations have been applied.\n");

    // `migrate` with no action defaults to `up`, like PocketBase.
    let default = run(&["migrate", "--dir", &data]);
    assert!(default.status.success(), "stderr: {}", stderr(&default));
    assert_eq!(stdout(&default), "No new migrations to apply.\n");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn down_with_empty_history_is_a_noop() {
    let dir = temp_dir("down");
    let data = dir_string(&dir.join("pb_data"));

    let output = run(&["migrate", "down", "--dir", &data]);
    assert!(output.status.success(), "stderr: {}", stderr(&output));
    assert_eq!(stdout(&output), "No migrations to revert.\n");

    let output = run(&["migrate", "down", "5", "--dir", &data]);
    assert!(output.status.success(), "stderr: {}", stderr(&output));
    assert_eq!(stdout(&output), "No migrations to revert.\n");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn create_writes_a_rust_stub() {
    let dir = temp_dir("create");
    let data = dir_string(&dir.join("pb_data"));
    let migrations = dir_string(&dir.join("pb_migrations"));

    let output = run(&[
        "migrate",
        "create",
        "add_widgets",
        "--migrationsDir",
        &migrations,
        "--dir",
        &data,
    ]);
    assert!(output.status.success(), "stderr: {}", stderr(&output));
    let printed = stdout(&output);
    assert!(
        printed.starts_with("Successfully created file \""),
        "unexpected output: {printed}"
    );

    let entries: Vec<_> = std::fs::read_dir(&migrations)
        .expect("migrations dir")
        .collect();
    assert_eq!(entries.len(), 1);
    let file = entries[0].as_ref().unwrap().file_name();
    let file = file.to_str().unwrap();
    assert!(file.ends_with("_add_widgets.rs"), "unexpected file {file}");
    let stub = std::fs::read_to_string(dir.join("pb_migrations").join(file)).unwrap();
    assert!(stub.contains("pub fn up(conn: &Connection)"));
    assert!(stub.contains("pub fn down(conn: &Connection)"));

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn global_dir_is_accepted_before_the_subcommand() {
    let dir = temp_dir("global-dir");
    let data = dir_string(&dir.join("pb_data"));

    let output = run(&["--dir", &data, "migrate", "up"]);
    assert!(output.status.success(), "stderr: {}", stderr(&output));
    assert_eq!(stdout(&output), "No new migrations to apply.\n");

    let output = run(&["--dir", &data, "migrate", "history"]);
    assert!(output.status.success(), "stderr: {}", stderr(&output));
    assert_eq!(stdout(&output), "No migrations have been applied.\n");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn history_reads_a_pocketbase_style_migration_table() {
    let dir = temp_dir("history-pb");
    let data = dir.join("pb_data");
    std::fs::create_dir_all(&data).unwrap();

    // Seed `_migrations` the way PocketBase v0.42 does: Unix microseconds.
    let conn = rusqlite::Connection::open(data.join("data.db")).unwrap();
    conn.execute_batch(
        "CREATE TABLE _migrations (
             file    VARCHAR(255) PRIMARY KEY NOT NULL,
             applied INTEGER NOT NULL
         );
         INSERT INTO _migrations (file, applied) VALUES
             ('1640988000_init.go', 1796034479696261),
             ('1778828400_normalize_indexes.go', 1796034479700219);",
    )
    .unwrap();
    drop(conn);

    let data_arg = dir_string(&data);
    let output = run(&["migrate", "history", "--dir", &data_arg]);
    assert!(output.status.success(), "stderr: {}", stderr(&output));
    let text = stdout(&output);
    assert!(text.starts_with("Applied migrations (2):"), "{text}");
    assert!(text.contains("1640988000_init.go"));
    assert!(text.contains("1778828400_normalize_indexes.go"));
    assert!(text.contains("2026-11-30"), "{text}");

    // Go migrations have no Rust counterpart, so down must refuse to fake it.
    let output = run(&["migrate", "down", "1", "--dir", &data_arg]);
    assert!(output.status.success(), "stderr: {}", stderr(&output));
    assert_eq!(
        stdout(&output),
        "No registered migrations to revert (2 applied migration(s) have no Rust counterpart in this binary).\n"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn unknown_action_fails_nonzero() {
    let dir = temp_dir("unknown");
    let data = dir_string(&dir.join("pb_data"));

    let output = run(&["migrate", "bogus", "--dir", &data]);
    assert!(!output.status.success());
    assert!(stderr(&output).contains("unrecognized subcommand"));

    let _ = std::fs::remove_dir_all(&dir);
}
