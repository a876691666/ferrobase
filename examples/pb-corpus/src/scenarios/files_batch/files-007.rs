//! files-007 — mount an S3 filesystem through OnFilesystemCreate.
//!
//! source: pocketonehq/pocketone
//!         https://github.com/pocketonehq/pocketone/blob/66e478fac0cc847d05b7ba9c0d5144f033e88096/ext/s3-fallback/storage.go#L203-L223
//!         (MIT, 66e478fac0cc847d05b7ba9c0d5144f033e88096)
//!         api_generation: v0.23+
//! go: the s3-fallback extension binds `OnFilesystemCreate` and supplies its
//!     own backend when the kind is mounted, leaving the settings-selected
//!     default to run otherwise:
//!
//!     app.OnFilesystemCreate().BindFunc(func(e *core.FilesystemCreateEvent) error {
//!         b, mounted := mounts[e.Kind]
//!         if !mounted {
//!             return e.Next()
//!         }
//!         ...
//!         e.Filesystem = fsys
//!         return nil
//!     })
//!
//! rust: `AppHooks::on_filesystem_create` is the same plain event
//!     (`ferrobase_core::app::{FilesystemKind, FilesystemCreateEvent}`): it
//!     fires once at `App::bootstrap` for the freshly published settings, and
//!     again from `App::reload_settings`/`App::save_settings` when the settings
//!     snapshot invalidates the cached filesystem. The event starts with
//!     `filesystem == None`, a handler calls `set_filesystem` to mount its own
//!     backend (the default is built only after the handlers run), and every
//!     later record-file operation uses the mounted storage.
//!
//! boundary: this package has no S3 client in scope, so the scenario mounts a
//!     second local `Storage` (the same `Arc<Storage>` the extension supplies
//!     in production) and observes the mount through an upload landing in the
//!     mounted directory.

use std::sync::{Arc, Mutex};

use ferrobase_core::app::FilesystemKind;

use super::{PNG_8X8, create_file_collection, start_server, upload_record};

/// One `OnFilesystemCreate` trigger, as the handler saw it.
#[derive(Debug, Clone)]
struct Seen {
    kind: FilesystemKind,
    had_filesystem: bool,
}

// id: files-007
#[tokio::test]
async fn files_007_filesystem_create_hook_mounts_the_storage() {
    // The filesystem the extension supplies. A second booted app provides a
    // real local `Storage`; only its `pb_data/storage` directory is used.
    let mount_source = crate::boot().await;
    let mount_dir = mount_source.data_dir().join("storage");
    let mount = mount_source
        .app()
        .async_storage()
        .expect("mount source storage")
        .shared();

    let seen: Arc<Mutex<Vec<Seen>>> = Arc::default();
    let log = Arc::clone(&seen);
    let hook_mount = Arc::clone(&mount);
    let app = crate::boot_with(move |hooks| {
        hooks.on_filesystem_create.bind(move |event| {
            let log = Arc::clone(&log);
            let hook_mount = Arc::clone(&hook_mount);
            Box::pin(async move {
                log.lock().expect("filesystem hook log").push(Seen {
                    kind: event.kind.clone(),
                    had_filesystem: event.filesystem.is_some(),
                });
                // `e.Filesystem = fsys`: the app builds no default when the
                // handler supplied one.
                event.set_filesystem(hook_mount);
                Ok(())
            })
        });
    })
    .await;

    // 1. Bootstrap fires the hook once for the record filesystem, before the
    //    default is built, and the supplied filesystem is the cached one.
    {
        let events = seen.lock().expect("filesystem hook log");
        assert_eq!(events.len(), 1, "one filesystem per bootstrap snapshot");
        assert_eq!(
            events[0].kind,
            FilesystemKind::Storage,
            "bootstrap creates the record-file filesystem"
        );
        assert!(
            !events[0].had_filesystem,
            "the default filesystem is built after the handlers run"
        );
    }
    assert!(
        Arc::ptr_eq(
            &app.app().async_storage().expect("app storage").shared(),
            &mount
        ),
        "the app must use the filesystem supplied at bootstrap"
    );

    // 2. Record files actually land in the mounted filesystem.
    let collection = create_file_collection(&app, "assets").await;
    let server = start_server(&app).await;
    let reply = upload_record(
        &server,
        "assets",
        &[("title", "logo")],
        "files",
        "logo.png",
        PNG_8X8,
        None,
    )
    .await;
    assert_eq!(reply.status, 200, "upload response: {}", reply.text());
    let created = reply.json();
    let record_id = created["id"].as_str().expect("record id");
    let filename = created["files"][0]
        .as_str()
        .expect("the record stored the upload");
    let mounted_file = mount_dir
        .join(&collection.id)
        .join(record_id)
        .join(filename);
    assert_eq!(
        std::fs::read(&mounted_file).expect("the mounted filesystem stored the upload"),
        PNG_8X8,
        "the upload was written through the mounted storage"
    );

    // 3. A settings reload publishes a new snapshot and fires the hook again;
    //    the rebuilt cache is the mounted filesystem, not the settings default.
    app.app().reload_settings().await.expect("reload settings");
    let events = seen.lock().expect("filesystem hook log").clone();
    assert_eq!(
        events.len(),
        2,
        "the settings reload creates a new filesystem and re-fires the hook"
    );
    assert_eq!(events[1].kind, FilesystemKind::Storage);
    assert!(
        !events[1].had_filesystem,
        "every trigger starts without a filesystem"
    );
    assert!(
        Arc::ptr_eq(
            &app.app()
                .async_storage()
                .expect("app storage after reload")
                .shared(),
            &mount
        ),
        "the reload keeps the hook-supplied filesystem"
    );

    // The file is still served through the mounted backend after the reload.
    let reply = server
        .request(
            http::Method::GET,
            &format!("/api/files/assets/{record_id}/{filename}"),
            None,
            http::HeaderMap::new(),
        )
        .await;
    assert_eq!(reply.status, 200, "download response: {}", reply.text());
    assert_eq!(reply.body, PNG_8X8);

    server.shutdown().await;
}
