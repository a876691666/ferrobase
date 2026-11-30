//! `_migrations` compatibility tests.
//!
//! The expected file list is captured from a real PocketBase v0.42.3 data
//! directory (`tests/fixtures/pocketbase_v0_42_3_migrations.txt`), not from the
//! Rust constant, so drift in either direction fails the suite.

use std::path::PathBuf;

use ferrobase_db::{
    Database, MIGRATIONS_TABLE, POCKETBASE_SYSTEM_MIGRATIONS, seed_pocketbase_system_migrations,
};

fn temp_dir(name: &str) -> PathBuf {
    std::env::temp_dir().join(format!(
        "ferrobase-db-migrations-{name}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ))
}

fn fixture_path() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/fixtures/pocketbase_v0_42_3_migrations.txt")
}

/// Parses the captured `file|applied` fixture.
fn captured_rows() -> Vec<(String, i64)> {
    let raw = std::fs::read_to_string(fixture_path()).expect("read Go migration fixture");
    raw.lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| {
            let (file, applied) = line.split_once('|').expect("fixture line is file|applied");
            (
                file.to_owned(),
                applied.parse::<i64>().expect("fixture applied timestamp"),
            )
        })
        .collect()
}

async fn history_rows(db: &Database) -> Vec<(String, i64)> {
    db.with_conn(|conn| {
        let mut stmt = conn.prepare(&format!(
            "SELECT file, applied FROM {MIGRATIONS_TABLE} ORDER BY applied, file"
        ))?;
        let rows = stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?;
        rows.collect()
    })
    .await
    .expect("read _migrations")
}

#[test]
fn builtin_list_matches_captured_go_oracle() {
    let captured = captured_rows();
    let files: Vec<&str> = captured.iter().map(|(file, _)| file.as_str()).collect();

    assert_eq!(
        files.as_slice(),
        &POCKETBASE_SYSTEM_MIGRATIONS,
        "Rust built-in migration names must match the Go v0.42.3 oracle"
    );
    assert!(
        captured.windows(2).all(|pair| pair[0].1 < pair[1].1),
        "Go applies the built-ins in strictly increasing `applied` order"
    );
}

#[tokio::test]
async fn fresh_database_seeds_go_compatible_history() {
    let dir = temp_dir("fresh");
    let _ = std::fs::remove_dir_all(&dir);
    let db = Database::open(dir.join("data.db")).await.expect("open db");

    let inserted = seed_pocketbase_system_migrations(&db)
        .await
        .expect("seed history");
    assert_eq!(inserted, POCKETBASE_SYSTEM_MIGRATIONS.to_vec());

    let rows = history_rows(&db).await;
    let files: Vec<&str> = rows.iter().map(|(file, _)| file.as_str()).collect();
    assert_eq!(files.as_slice(), &POCKETBASE_SYSTEM_MIGRATIONS);
    assert!(
        rows.iter()
            .all(|(_, applied)| *applied >= 1_000_000_000_000_000),
        "PocketBase v0.42 stores Unix microseconds: {rows:?}"
    );
    assert!(
        rows.windows(2).all(|pair| pair[0].1 < pair[1].1),
        "seeded rows must keep the Go apply order: {rows:?}"
    );

    // A second bootstrap (or `migrate up`) is a no-op and never duplicates.
    assert!(
        seed_pocketbase_system_migrations(&db)
            .await
            .expect("reseed")
            .is_empty()
    );
    assert_eq!(
        history_rows(&db).await.len(),
        POCKETBASE_SYSTEM_MIGRATIONS.len()
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn go_managed_history_is_never_modified() {
    let dir = temp_dir("go-history");
    let _ = std::fs::remove_dir_all(&dir);
    let db = Database::open(dir.join("data.db")).await.expect("open db");

    // A Go directory always carries `.go` rows. Simulate a deliberately
    // partial history (e.g. an older PocketBase) and a user JS migration:
    // Ferrobase must not invent the missing system rows or rewrite anything.
    db.with_write(|conn| {
        conn.execute(
            &format!("INSERT INTO {MIGRATIONS_TABLE} (file, applied) VALUES (?1, ?2)"),
            rusqlite::params!["1640988000_init.go", 1796034479696261_i64],
        )?;
        conn.execute(
            &format!("INSERT INTO {MIGRATIONS_TABLE} (file, applied) VALUES (?1, ?2)"),
            rusqlite::params!["1796034486000000_add_widgets.js", 1796034486000000_i64],
        )?;
        Ok(())
    })
    .await
    .expect("seed Go history");

    let before = history_rows(&db).await;
    assert!(
        seed_pocketbase_system_migrations(&db)
            .await
            .expect("seed history")
            .is_empty(),
        "a Go-owned history must not be seeded"
    );
    assert_eq!(
        history_rows(&db).await,
        before,
        "Go `_migrations` rows must be untouched"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn ferrobase_user_migrations_are_preserved_and_builtins_appended() {
    let dir = temp_dir("rs-user");
    let _ = std::fs::remove_dir_all(&dir);
    let db = Database::open(dir.join("data.db")).await.expect("open db");

    db.with_write(|conn| {
        conn.execute(
            &format!("INSERT INTO {MIGRATIONS_TABLE} (file, applied) VALUES (?1, ?2)"),
            rusqlite::params!["1796034486_add_widgets.rs", 1796034486000000_i64],
        )?;
        Ok(())
    })
    .await
    .expect("seed user migration");

    let inserted = seed_pocketbase_system_migrations(&db)
        .await
        .expect("seed history");
    assert_eq!(inserted, POCKETBASE_SYSTEM_MIGRATIONS.to_vec());

    let rows = history_rows(&db).await;
    assert_eq!(rows.len(), POCKETBASE_SYSTEM_MIGRATIONS.len() + 1);
    assert!(
        rows.iter()
            .any(|(file, applied)| file == "1796034486_add_widgets.rs"
                && *applied == 1796034486000000),
        "the user migration row must be preserved verbatim: {rows:?}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}
