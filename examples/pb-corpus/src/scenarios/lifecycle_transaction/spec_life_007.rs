// id: spec-platform-migrations-004
// pb_ref: Go/PocketBase baseline migrations and JS migration rejection —
// core/migrations_runner.go:246 (PocketBase v0.42.3)
// design intent: PocketBase's eight stock system migration file names are
// pre-recorded as applied, so a data directory created by PocketBase opens
// unchanged in Ferrobase (and vice versa). Ferrobase has no JavaScript migration
// loader, so a `pb_migrations/*.js` file is rejected loudly at startup instead of
// being silently ignored, while the Rust stubs and an empty directory are
// accepted. `migrate history` lists the recorded epochs.
//
// 场景摘要：boot 一个 Ferrobase data dir → `_migrations` 恰含 PocketBase 的 8
// 个 system 文件名且 boot 成功；`migrate history` 列出这 8 条（含时间）；
// `pb_migrations/*.js` 存在时 `migrate up` 退出非 0 并给出 "no JavaScript
// migration loader" 的显式错误；只有 `.rs`/空目录时命令继续工作。
//
// Note：JS 拒绝逻辑在 binary-only 的 `ferrobase-cli` crate 中，pb-corpus 无法
// 以 lib 依赖引入（Cargo.toml 本票只读），因此通过 `super::run_cli` 跑真实
// CLI；这也是 `serve`/`migrate` 启动时执行同一检查的入口。

use std::fs;

use ferrobase_db::{MigrationsRunner, POCKETBASE_SYSTEM_MIGRATIONS};
use ferrobase_testkit::TempDir;

use super::run_cli;
use crate::boot;

#[tokio::test]
async fn spec_life_007_pocketbase_baseline_history_is_recorded_and_js_migrations_are_rejected() {
    // A Ferrobase boot records PocketBase's system history, which is what lets a
    // Go-created pb_data open unchanged.
    let app = boot().await;
    assert!(app.app().is_bootstrapped());
    let history = MigrationsRunner::new()
        .applied(app.app().db())
        .await
        .expect("read _migrations");
    assert_eq!(
        history,
        POCKETBASE_SYSTEM_MIGRATIONS
            .iter()
            .map(|file| (*file).to_owned())
            .collect::<Vec<_>>(),
        "the fresh boot records exactly PocketBase's eight stock migrations"
    );
    assert_eq!(history.len(), 8);
    assert_eq!(
        history[0], "1640988000_aux_init.go",
        "the auxiliary init migration is the first stock row"
    );

    // `migrate history` lists the recorded epochs on a CLI-created directory.
    let temp = TempDir::new("pb-corpus-spec-life-007").expect("create the temporary root");
    let data_dir = temp.path().join("pb_data");
    let migrations_dir = temp.path().join("pb_migrations");
    let data = data_dir.to_str().expect("utf-8 data dir").to_owned();
    let migrations = migrations_dir
        .to_str()
        .expect("utf-8 migrations dir")
        .to_owned();
    fs::create_dir_all(&migrations_dir).expect("create the migrations directory");

    let output = run_cli(&[
        "--dir",
        &data,
        "--migrationsDir",
        &migrations,
        "migrate",
        "history",
    ]);
    assert!(
        output.status.success(),
        "migrate history failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("Applied migrations (8):"),
        "history lists the eight stock rows: {stdout}"
    );
    for file in POCKETBASE_SYSTEM_MIGRATIONS {
        assert!(stdout.contains(file), "history lists {file}: {stdout}");
    }

    // An empty migrations directory and Rust stubs are accepted (PocketBase
    // ignores them too); only JS/TS files are refused.
    let output = run_cli(&[
        "--dir",
        &data,
        "--migrationsDir",
        &migrations,
        "migrate",
        "history",
    ]);
    assert!(output.status.success(), "the empty directory is accepted");

    fs::write(
        migrations_dir.join("1796034600_add_users.rs"),
        "// a compiled Rust migration stub\n",
    )
    .expect("write the rust stub");
    let output = run_cli(&[
        "--dir",
        &data,
        "--migrationsDir",
        &migrations,
        "migrate",
        "history",
    ]);
    assert!(
        output.status.success(),
        "a Rust stub is not a JS migration: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    // A `.js` migration is an explicit, loud failure — never a silent skip.
    let js_path = migrations_dir.join("1796034601_add_users.js");
    fs::write(&js_path, "migrate((app) => {}, (app) => {});").expect("write the JS migration");
    let js_data_dir = temp.path().join("pb_data_js");
    let js_data = js_data_dir.to_str().expect("utf-8 data dir").to_owned();
    let output = run_cli(&[
        "--dir",
        &js_data,
        "--migrationsDir",
        &migrations,
        "migrate",
        "up",
    ]);
    assert!(
        !output.status.success(),
        "a JS migration must make the command fail"
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("user JavaScript migrations"),
        "the error names the JS migrations: {stderr}"
    );
    assert!(
        stderr.contains("1796034601_add_users.js"),
        "the error names the offending file: {stderr}"
    );
    assert!(
        stderr.contains("no JavaScript migration loader"),
        "the error explains why Ferrobase refuses: {stderr}"
    );
    assert!(
        stderr.contains("port these migrations to compiled Rust migrations"),
        "the error tells the user how to proceed: {stderr}"
    );
    assert!(
        !js_data_dir.join("data.db").exists(),
        "the check runs before the database is opened, so no partial boot happens"
    );
}
