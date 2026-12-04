// id: spec-platform-migrations-002
// pb_ref: `migrate create` template generation —
// plugins/migratecmd/migratecmd.go:146 (PocketBase v0.42.3)
// design intent: `migrate create <name>` writes a Unix-timestamp-prefixed
// migration file from the command's template and refuses to overwrite an
// existing file. Ferrobase emits the Rust stub (there is no JS loader) with the
// same `<unix>_<name>.rs` naming and an inert `up`/`down` pair that can be
// registered in the compiled migration registry.
//
// 场景摘要：`migrate create add_users` → 新建 `<unix>_add_users.rs`，内容含
// up/down 桩；同一秒再跑一次 → 报错（或生成不同名）且首个文件字节不变；
// 生成的文件名可以被注册并 apply 到 `_migrations` 历史。
//
// Note：`create_migration` 位于 binary-only 的 `ferrobase-cli` crate
// （没有 lib target），pb-corpus 的 Cargo.toml（本票只读）无法声明它。场景因此
// 通过 `super::run_cli` 驱动真实的 `ferrobase` CLI 二进制——仍是产品代码，
// 不是重写的模板逻辑；二进制缺失时 run_cli 会先 `cargo build -p
// ferrobase-cli`。

use std::fs;
use std::path::Path;

use ferrobase_db::{Migration, MigrationsRunner};
use ferrobase_testkit::TempDir;

use super::{run_cli, scalar};
use crate::boot;

fn migration_files(dir: &Path) -> Vec<std::path::PathBuf> {
    let mut files: Vec<_> = fs::read_dir(dir)
        .expect("read the migrations directory")
        .map(|entry| entry.expect("read a migrations entry").path())
        .filter(|path| path.extension() == Some(std::ffi::OsStr::new("rs")))
        .collect();
    files.sort();
    files
}

#[tokio::test]
async fn spec_life_006_migrate_create_writes_a_timestamped_stub_without_overwriting() {
    let temp = TempDir::new("pb-corpus-spec-life-006").expect("create the temporary root");
    let data_dir = temp.path().join("pb_data");
    let migrations_dir = temp.path().join("pb_migrations");
    let data = data_dir.to_str().expect("utf-8 data dir").to_owned();
    let migrations = migrations_dir
        .to_str()
        .expect("utf-8 migrations dir")
        .to_owned();

    let output = run_cli(&[
        "--dir",
        &data,
        "--migrationsDir",
        &migrations,
        "migrate",
        "create",
        "add_users",
    ]);
    assert!(
        output.status.success(),
        "migrate create failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        String::from_utf8_lossy(&output.stdout).contains("Successfully created file"),
        "stdout: {}",
        String::from_utf8_lossy(&output.stdout)
    );

    let files = migration_files(&migrations_dir);
    assert_eq!(files.len(), 1, "exactly one stub was written: {files:?}");
    let first = files[0].clone();
    let file_name = first
        .file_name()
        .and_then(|name| name.to_str())
        .expect("utf-8 file name")
        .to_owned();
    let (stamp, rest) = file_name
        .split_once('_')
        .expect("the file name is <unix>_<name>.rs");
    assert!(
        stamp.len() == 10 && stamp.bytes().all(|byte| byte.is_ascii_digit()),
        "the prefix is a Unix-seconds timestamp: {file_name}"
    );
    assert!(
        stamp.parse::<u64>().expect("numeric timestamp") > 1_600_000_000,
        "the timestamp is the current Unix time: {file_name}"
    );
    assert_eq!(
        rest, "add_users.rs",
        "the requested name is preserved verbatim"
    );

    let stub = fs::read_to_string(&first).expect("read the generated stub");
    assert!(
        stub.contains(&format!("\"{file_name}\"")),
        "the stub names its own file"
    );
    assert!(stub.contains("pub fn up(conn: &Connection)"), "up stub");
    assert!(stub.contains("pub fn down(conn: &Connection)"), "down stub");
    assert!(
        stub.contains("ferrobase_db::Migration"),
        "the stub documents its registration"
    );
    let first_bytes = stub.clone();

    // A second run in the same second must never clobber the first file:
    // either it errors on the existing path or (next second) writes a distinct
    // name. Both branches keep the first file byte-for-byte.
    let output = run_cli(&[
        "--dir",
        &data,
        "--migrationsDir",
        &migrations,
        "migrate",
        "create",
        "add_users",
    ]);
    let files_after = migration_files(&migrations_dir);
    if output.status.success() {
        assert_eq!(
            files_after.len(),
            2,
            "a distinct second name: {files_after:?}"
        );
        assert!(files_after.contains(&first));
    } else {
        assert_eq!(files_after, vec![first.clone()]);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.contains("create migration file") || stderr.contains("File exists"),
            "the refusal names the existing file: {stderr}"
        );
    }
    assert_eq!(
        fs::read_to_string(&first).expect("re-read the generated stub"),
        first_bytes,
        "migrate create never overwrites an existing migration"
    );

    // The generated file name is the history key: registering it under that
    // exact name applies it and records one `_migrations` row.
    let leaked: &'static str = Box::leak(file_name.into_boxed_str());
    let app = boot().await;
    let mut runner = MigrationsRunner::new();
    runner.register(Migration {
        file: leaked,
        up: |conn| conn.execute_batch("CREATE TABLE spec_created_migration (id TEXT)"),
        down: |conn| conn.execute_batch("DROP TABLE spec_created_migration"),
    });
    let applied = runner
        .up(app.app().db())
        .await
        .expect("apply the created migration");
    assert_eq!(applied, [leaked.to_owned()]);
    assert_eq!(
        scalar(app.app(), "SELECT COUNT(*) FROM spec_created_migration")
            .await
            .expect("the created migration's table exists"),
        0
    );
    assert!(
        runner
            .applied(app.app().db())
            .await
            .expect("read _migrations")
            .iter()
            .any(|file| file == leaked)
    );
}
