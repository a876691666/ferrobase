// id: set-011
// id: spec-platform-migrations-003 (same automigrate scenario as set-011)
// source: pocketbase/pocketbase
//         https://github.com/pocketbase/pocketbase/blob/7f2773ec234b62d0b80ca47c508397cb3d0da3ea/plugins/migratecmd/migratecmd.go#L76-L88
//         (MIT, 7f2773ec234b62d0b80ca47c508397cb3d0da3ea)
// license: MIT, commit 7f2773ec234b62d0b80ca47c508397cb3d0da3ea
// pb_ref: plugins/migratecmd/migratecmd.go:76-88 (`if p.config.Automigrate {
//         p.app.OnCollectionCreateRequest().BindFunc(p.automigrateOnCollectionChange);
//         p.app.OnCollectionUpdateRequest().BindFunc(...);
//         p.app.OnCollectionDeleteRequest().BindFunc(...) }`).
//
// design intent (from the PocketBase source): when automigrate is enabled, the
// bundled `migratecmd` plugin binds the three collection request hooks. After
// each create/update/delete it snapshots the committed collection into a
// timestamped migration file (and records it in `_migrations`), so a schema
// change made from the dashboard is replayable from source control.
//
// Ferrobase mapping: `ferrobase_cli::migrate::Automigrate` is the port, bound on
// the same three collection request hooks by `serve` (default-on, like
// PocketBase). It lives in the `ferrobase-cli` **binary** crate, and this
// package's `Cargo.toml` cannot gain a dependency on it (the ticket's boundary),
// so the scenario drives the shipped binary as a subprocess: create a superuser,
// serve, create a collection through the real API, and assert the snapshot file
// appears in `--migrationsDir`.
//
// deferred: in-process access to `Automigrate` (binary-only surface).

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::Duration;

use ferrobase_testkit::{TempDir, free_port};
use http::{HeaderMap, Method, StatusCode};

use crate::scenarios::lifecycle_transaction::ferrobase_cli;

/// Kills the child server on drop so a failing assertion cannot leak it.
struct ServeProcess(Option<Child>);

impl Drop for ServeProcess {
    fn drop(&mut self) {
        if let Some(mut child) = self.0.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

fn run_cli(dir: &Path, migrations: &Path, args: &[&str]) -> std::process::Output {
    Command::new(ferrobase_cli())
        .arg("--dir")
        .arg(dir)
        .arg("--migrationsDir")
        .arg(migrations)
        .args(args)
        .output()
        .expect("run the ferrobase CLI")
}

/// Returns the generated automigration file names in `dir`.
fn migration_files(dir: &Path) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    entries
        .filter_map(|entry| entry.ok().map(|entry| entry.path()))
        .filter(|path| path.extension().is_some_and(|extension| extension == "rs"))
        .collect()
}

#[tokio::test]
async fn set_011_automigrate_writes_a_migration_file_on_collection_create() {
    let temp = TempDir::new("pb-corpus-automigrate").expect("create the automigrate temp dir");
    let data_dir = temp.path().join("pb_data");
    let migrations_dir = temp.path().join("pb_migrations");
    let port = free_port();
    let base_url = format!("http://127.0.0.1:{port}");

    // The first superuser is a CLI/bootstrap operation (PocketBase's own docs
    // seed it the same way); every later step goes through the HTTP API.
    let output = run_cli(
        &data_dir,
        &migrations_dir,
        &[
            "superuser",
            "create",
            "automigrate@corpus.local",
            "corpus-pass",
        ],
    );
    assert!(
        output.status.success(),
        "superuser create failed: {}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );

    // `serve` with the default `--automigrate` (PocketBase's `Config{Automigrate:
    // true}`), which binds the three collection request hooks.
    let child = Command::new(ferrobase_cli())
        .arg("--dir")
        .arg(&data_dir)
        .arg("--migrationsDir")
        .arg(&migrations_dir)
        .args(["serve", "--http", &format!("127.0.0.1:{port}"), "--dev"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn `ferrobase serve`");
    let _server = ServeProcess(Some(child));

    // Wait for the listener. The budget is generous on purpose: a fresh debug
    // `ferrobase` binary can need several seconds to boot while `cargo test
    // --workspace` runs every other test binary at once, and a tighter loop
    // (5s) flakes under that load even though the server starts in ~0.5s alone.
    let mut ready = false;
    for _ in 0..2_400 {
        if tokio::net::TcpStream::connect(("127.0.0.1", port))
            .await
            .is_ok()
        {
            ready = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(ready, "the automigrate server never accepted connections");

    // Log in and create the collection through the real API.
    let login = ferrobase_testkit::request(
        &base_url,
        Method::POST,
        "/api/collections/_superusers/auth-with-password",
        Some(serde_json::json!({
            "identity": "automigrate@corpus.local",
            "password": "corpus-pass",
        })),
        HeaderMap::new(),
    )
    .await;
    assert_eq!(login.status, StatusCode::OK, "login: {}", login.text());
    let token = login.json()["token"]
        .as_str()
        .expect("login token")
        .to_owned();

    let mut headers = HeaderMap::new();
    headers.insert(
        "authorization",
        token.parse().expect("valid authorization header"),
    );
    let created = ferrobase_testkit::request(
        &base_url,
        Method::POST,
        "/api/collections",
        Some(serde_json::json!({
            "name": "widgets",
            "type": "base",
            "fields": [{"name": "title", "type": "text"}],
        })),
        headers,
    )
    .await;
    assert_eq!(
        created.status,
        StatusCode::OK,
        "collection create: {}",
        created.text()
    );

    // The create request hook wrote the snapshot after the commit.
    let mut generated = Vec::new();
    for _ in 0..200 {
        generated = migration_files(&migrations_dir);
        if !generated.is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert_eq!(
        generated.len(),
        1,
        "exactly one automigration snapshot for one collection create: {generated:?}"
    );
    let file = &generated[0];
    let name = file
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("");
    assert!(
        name.ends_with("_created_widgets.rs"),
        "PocketBase's `<unix>_created_<name>` file name, got {name:?}"
    );
    let snapshot = std::fs::read_to_string(file).expect("read the automigration");
    assert!(
        snapshot.contains("widgets") && snapshot.contains("title"),
        "the snapshot records the committed collection: {snapshot}"
    );
}
