// id: spec-platform-migrations-001
// pb_ref: _migrations history, up and down semantics —
// core/migrations_runner.go:122 (PocketBase v0.42.3)
// design intent: migrations are applied in registration (file) order, and each
// one is committed together with its `_migrations` row carrying the applied
// timestamp. Re-running `up` is a no-op, `down N` reverts the last N in reverse
// order and deletes exactly those history rows, and a failing migration leaves
// neither its DDL nor its history row behind.
//
// 场景摘要：register 两个 migration；up → 两张表都在、`_migrations` 恰好多 2
// 行且 applied > 0；再 up → 空；down 1 → 第二张表没了、历史剩一行；失败
// migration → 报错、无表、无历史行。

use ferrobase_db::{Migration, MigrationsRunner, POCKETBASE_SYSTEM_MIGRATIONS};

use super::scalar;
use crate::boot;

const FIRST: &str = "1796034501_spec_migrations_one.rs";
const SECOND: &str = "1796034502_spec_migrations_two.rs";

async fn table_exists(app: &ferrobase_testkit::TestApp, name: &str) -> bool {
    scalar(
        app.app(),
        &format!("SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = '{name}'"),
    )
    .await
    .expect("query the schema")
        == 1
}

async fn history_len(app: &ferrobase_testkit::TestApp) -> i64 {
    scalar(app.app(), "SELECT COUNT(*) FROM _migrations")
        .await
        .expect("count _migrations")
}

#[tokio::test]
async fn spec_life_005_migrations_record_history_and_down_reverts_the_last_steps() {
    let app = boot().await;
    let db = app.app().db();
    let baseline = history_len(&app).await;
    assert!(
        baseline >= POCKETBASE_SYSTEM_MIGRATIONS.len() as i64,
        "the system migration history is present: {baseline}"
    );

    let mut runner = MigrationsRunner::new();
    runner.register(Migration {
        file: FIRST,
        up: |conn| conn.execute_batch("CREATE TABLE spec_migrations_one (id TEXT PRIMARY KEY)"),
        down: |conn| conn.execute_batch("DROP TABLE spec_migrations_one"),
    });
    runner.register(Migration {
        file: SECOND,
        up: |conn| conn.execute_batch("CREATE TABLE spec_migrations_two (id TEXT PRIMARY KEY)"),
        down: |conn| conn.execute_batch("DROP TABLE spec_migrations_two"),
    });

    let applied = runner.up(db).await.expect("apply both migrations");
    assert_eq!(
        applied,
        [FIRST.to_owned(), SECOND.to_owned()],
        "migrations apply in registration order"
    );
    assert!(table_exists(&app, "spec_migrations_one").await);
    assert!(table_exists(&app, "spec_migrations_two").await);
    assert_eq!(history_len(&app).await, baseline + 2);
    let stamped = scalar(
        app.app(),
        &format!(
            "SELECT COUNT(*) FROM _migrations WHERE applied > 0 AND file IN ('{FIRST}', '{SECOND}')"
        ),
    )
    .await
    .expect("read applied timestamps");
    assert_eq!(stamped, 2, "each row carries its applied timestamp");

    // A second `up` skips both files and changes nothing.
    let reapplied = runner.up(db).await.expect("re-run up");
    assert!(reapplied.is_empty(), "up is idempotent: {reapplied:?}");
    assert_eq!(history_len(&app).await, baseline + 2);

    // `down 1` reverts the most recently applied file and deletes its row.
    let reverted = runner.down(db, 1).await.expect("revert one migration");
    assert_eq!(reverted, [SECOND.to_owned()]);
    assert!(
        !table_exists(&app, "spec_migrations_two").await,
        "the reverted table is dropped"
    );
    assert!(
        table_exists(&app, "spec_migrations_one").await,
        "the earlier migration is untouched"
    );
    assert_eq!(history_len(&app).await, baseline + 1);

    // Reverting the last step leaves only the baseline history.
    let reverted = runner
        .down(db, 1)
        .await
        .expect("revert the first migration");
    assert_eq!(reverted, [FIRST.to_owned()]);
    assert!(!table_exists(&app, "spec_migrations_one").await);
    assert_eq!(history_len(&app).await, baseline);

    // A failing migration rolls its DDL and its history row back.
    let mut failing = MigrationsRunner::new();
    failing.register(Migration {
        file: "1796034503_spec_migrations_broken.rs",
        up: |conn| {
            conn.execute_batch(
                "CREATE TABLE spec_migrations_broken (id TEXT);
                 SELECT * FROM spec_migrations_missing",
            )
        },
        down: |conn| conn.execute_batch("DROP TABLE spec_migrations_broken"),
    });
    let error = failing
        .up(db)
        .await
        .expect_err("the broken migration must fail");
    assert!(
        error
            .to_string()
            .contains("1796034503_spec_migrations_broken.rs"),
        "the runner names the failing file: {error}"
    );
    assert!(!table_exists(&app, "spec_migrations_broken").await);
    assert_eq!(
        history_len(&app).await,
        baseline,
        "no history row is kept for a rolled-back migration"
    );
}
