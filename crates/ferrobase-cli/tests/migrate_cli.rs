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

fn run_in(cwd: &Path, args: &[&str]) -> Output {
    Command::new(BIN)
        .args(args)
        .current_dir(cwd)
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

/// Built-in migration names captured from a Go PocketBase v0.42.3 data dir.
fn expected_migrations() -> Vec<String> {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/fixtures/pocketbase_v0_42_3_migrations.txt");
    std::fs::read_to_string(&path)
        .expect("read captured Go migration fixture")
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| {
            line.split_once('|')
                .expect("fixture line is file|applied")
                .0
                .to_owned()
        })
        .collect()
}

fn stored_migrations(db: &Path) -> Vec<(String, i64)> {
    let conn = rusqlite::Connection::open(db).unwrap();
    let mut stmt = conn
        .prepare("SELECT file, applied FROM _migrations ORDER BY applied, file")
        .unwrap();
    let rows = stmt
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
        .unwrap();
    rows.collect::<rusqlite::Result<Vec<_>>>().unwrap()
}

fn assert_rows_match_expectation(rows: &[(String, i64)]) {
    let expected = expected_migrations();
    let expected_refs: Vec<&str> = expected.iter().map(String::as_str).collect();
    let files: Vec<&str> = rows.iter().map(|(file, _)| file.as_str()).collect();
    assert_eq!(files, expected_refs, "unexpected `_migrations` rows");
    assert!(
        rows.iter()
            .all(|(_, applied)| *applied >= 1_000_000_000_000_000),
        "PocketBase v0.42 stores Unix microseconds: {rows:?}"
    );
    assert!(
        rows.windows(2).all(|pair| pair[0].1 < pair[1].1),
        "rows must preserve Go's apply order: {rows:?}"
    );
}

#[test]
fn up_is_idempotent_and_records_go_history() {
    let dir = temp_dir("up");
    let data = dir_string(&dir.join("pb_data"));

    let first = run(&["migrate", "up", "--dir", &data]);
    assert!(first.status.success(), "stderr: {}", stderr(&first));
    // The Ferrobase registry stays empty: Ferrobase-native migrations are
    // opt-in and none are compiled in, so `up` reports PocketBase's wording.
    assert_eq!(stdout(&first), "No new migrations to apply.\n");

    // Running up again must not fail, duplicate history or recreate the app.
    let second = run(&["migrate", "up", "--dir", &data]);
    assert!(second.status.success(), "stderr: {}", stderr(&second));
    assert_eq!(stdout(&second), "No new migrations to apply.\n");
    assert!(dir.join("pb_data/data.db").exists());

    // `up` leaves a usable Ferrobase app behind: the six bootstrap collections
    // exist even before the first `serve`, and the Go system history is seeded.
    let conn = rusqlite::Connection::open(dir.join("pb_data/data.db")).unwrap();
    let collections: i64 = conn
        .query_row("SELECT COUNT(*) FROM _collections", [], |row| row.get(0))
        .unwrap();
    assert_eq!(collections, 6);
    drop(conn);

    assert_rows_match_expectation(&stored_migrations(&dir.join("pb_data/data.db")));

    let history = run(&["migrate", "history", "--dir", &data]);
    assert!(history.status.success(), "stderr: {}", stderr(&history));
    let text = stdout(&history);
    let expected = expected_migrations();
    assert!(
        text.starts_with(&format!("Applied migrations ({}):", expected.len())),
        "{text}"
    );
    let mut last = 0;
    for file in &expected {
        let position = text.find(file).unwrap_or_else(|| panic!("{file} missing"));
        assert!(position >= last, "{file} out of order in:\n{text}");
        last = position;
    }

    // `migrate` with no action defaults to `up`, like PocketBase.
    let default = run(&["migrate", "--dir", &data]);
    assert!(default.status.success(), "stderr: {}", stderr(&default));
    assert_eq!(stdout(&default), "No new migrations to apply.\n");
    assert_eq!(
        stored_migrations(&dir.join("pb_data/data.db")).len(),
        expected.len()
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn down_with_only_builtin_history_prompts_and_cancels_on_eof() {
    let dir = temp_dir("down");
    let data = dir_string(&dir.join("pb_data"));
    let expected = expected_migrations();
    let newest = expected.last().expect("built-in migrations").clone();

    // `Command::output()` gives the child EOF on stdin, exactly like a script
    // or CI invocation. PocketBase prints the prompt to stderr, cancels with
    // exit code 0 and leaves `_migrations` untouched.
    let output = run(&["migrate", "down", "--dir", &data]);
    assert!(output.status.success(), "stderr: {}", stderr(&output));
    assert_eq!(stdout(&output), "The command has been cancelled\n");
    let prompt = stderr(&output);
    assert!(prompt.starts_with('\n'), "prompt: {prompt:?}");
    assert!(prompt.contains(&newest), "prompt: {prompt:?}");
    assert!(
        prompt.contains("Do you really want to revert the last 1 applied migration(s)? (y/N) "),
        "prompt: {prompt:?}"
    );
    assert_eq!(
        stored_migrations(&dir.join("pb_data/data.db")).len(),
        expected.len()
    );

    let output = run(&["migrate", "down", "5", "--dir", &data]);
    assert!(output.status.success(), "stderr: {}", stderr(&output));
    assert_eq!(stdout(&output), "The command has been cancelled\n");
    let prompt = stderr(&output);
    assert!(
        prompt.contains("Do you really want to revert the last 5 applied migration(s)? (y/N) "),
        "prompt: {prompt:?}"
    );
    // Go lists the newest names first.
    let first = prompt.split('\n').nth(1).unwrap_or_default();
    assert_eq!(first, newest, "prompt: {prompt:?}");
    assert_eq!(
        stored_migrations(&dir.join("pb_data/data.db")).len(),
        expected.len()
    );

    // Confirming is honest: Ferrobase cannot run a `down` for PocketBase's
    // built-in migrations and must not pretend it did.
    let mut child = Command::new(BIN)
        .args(["migrate", "down", "--dir", &data])
        .current_dir(std::env::temp_dir())
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("spawn ferrobase");
    {
        use std::io::Write as _;
        child
            .stdin
            .as_mut()
            .expect("stdin")
            .write_all(b"y\n")
            .expect("answer prompt");
    }
    let output = child.wait_with_output().expect("wait for ferrobase");
    assert!(!output.status.success());
    assert!(
        stderr(&output).contains("has no compiled down migration"),
        "stderr: {}",
        stderr(&output)
    );
    assert_eq!(
        stored_migrations(&dir.join("pb_data/data.db")).len(),
        expected.len()
    );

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
    let expected = expected_migrations();

    let output = run(&["--dir", &data, "migrate", "up"]);
    assert!(output.status.success(), "stderr: {}", stderr(&output));
    assert_eq!(stdout(&output), "No new migrations to apply.\n");

    let output = run(&["--dir", &data, "migrate", "history"]);
    assert!(output.status.success(), "stderr: {}", stderr(&output));
    let text = stdout(&output);
    assert!(
        text.starts_with(&format!("Applied migrations ({}):", expected.len())),
        "{text}"
    );
    assert!(text.contains(&expected[0]), "{text}");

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

    // This is a Go-owned (partial) history: Ferrobase must not fill in the
    // missing system rows, because that would silently claim migrations Go has
    // not applied yet.
    assert_eq!(
        stored_migrations(&data.join("data.db")),
        vec![
            ("1640988000_init.go".to_owned(), 1796034479696261),
            (
                "1778828400_normalize_indexes.go".to_owned(),
                1796034479700219
            ),
        ]
    );

    // Go migrations have no Rust counterpart, so down prompts like Go and
    // cancels on EOF instead of faking a reversion.
    let output = run(&["migrate", "down", "1", "--dir", &data_arg]);
    assert!(output.status.success(), "stderr: {}", stderr(&output));
    assert_eq!(stdout(&output), "The command has been cancelled\n");
    let prompt = stderr(&output);
    assert!(
        prompt.contains("1778828400_normalize_indexes.go"),
        "{prompt:?}"
    );
    assert_eq!(
        stored_migrations(&data.join("data.db")),
        vec![
            ("1640988000_init.go".to_owned(), 1796034479696261),
            (
                "1778828400_normalize_indexes.go".to_owned(),
                1796034479700219
            ),
        ]
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn superuser_boot_writes_go_compatible_history() {
    let dir = temp_dir("superuser-history");
    let data = dir_string(&dir.join("pb_data"));

    let output = run(&[
        "superuser",
        "create",
        "boot@example.com",
        "pass12345",
        "--dir",
        &data,
    ]);
    assert!(output.status.success(), "stderr: {}", stderr(&output));
    assert_rows_match_expectation(&stored_migrations(&dir.join("pb_data/data.db")));

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn pre_fix_ferrobase_dir_gets_its_history_repaired() {
    let dir = temp_dir("repair");
    let data = dir_string(&dir.join("pb_data"));

    // A directory created by a pre-fix Ferrobase has the schema but no rows.
    let output = run(&["migrate", "up", "--dir", &data]);
    assert!(output.status.success(), "stderr: {}", stderr(&output));

    let db_path = dir.join("pb_data/data.db");
    {
        let conn = rusqlite::Connection::open(&db_path).unwrap();
        conn.execute("DELETE FROM _migrations", []).unwrap();
    }
    assert!(stored_migrations(&db_path).is_empty());

    let output = run(&["migrate", "up", "--dir", &data]);
    assert!(output.status.success(), "stderr: {}", stderr(&output));
    assert_eq!(stdout(&output), "No new migrations to apply.\n");
    assert_rows_match_expectation(&stored_migrations(&db_path));

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn user_migration_files_are_never_marked_applied() {
    let dir = temp_dir("user-file");
    let cwd = dir.join("cwd");
    let migrations = cwd.join("pb_migrations");
    std::fs::create_dir_all(&migrations).unwrap();
    std::fs::write(
        migrations.join("1796034486_add_widgets.rs"),
        "// inert stub\n",
    )
    .unwrap();
    let data = dir_string(&dir.join("pb_data"));

    let output = run_in(&cwd, &["migrate", "up", "--dir", &data]);
    assert!(output.status.success(), "stderr: {}", stderr(&output));

    let rows = stored_migrations(&dir.join("pb_data/data.db"));
    assert_rows_match_expectation(&rows);
    assert!(
        rows.iter()
            .all(|(file, _)| file != "1796034486_add_widgets.rs"),
        "a migration file on disk must not be recorded as applied: {rows:?}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn unknown_action_matches_go_exit_code_and_wording() {
    let dir = temp_dir("unknown");
    let data = dir_string(&dir.join("pb_data"));

    let output = run(&["migrate", "bogus", "--dir", &data]);
    assert_eq!(output.status.code(), Some(1), "stderr: {}", stderr(&output));
    assert_eq!(stderr(&output), "unsupported command: \"bogus\"\n");
    assert!(stdout(&output).is_empty());

    let _ = std::fs::remove_dir_all(&dir);
}
