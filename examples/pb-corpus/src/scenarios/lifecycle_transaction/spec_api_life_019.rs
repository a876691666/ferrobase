// id: life-019
// source: pocketonehq/pocketone
//         https://github.com/pocketonehq/pocketone/blob/66e478fac0cc847d05b7ba9c0d5144f033e88096/ext/pitr/pitr.go#L209-L217
//         (MIT, 66e478fac0cc847d05b7ba9c0d5144f033e88096)
// license: MIT, commit 66e478fac0cc847d05b7ba9c0d5144f033e88096
// pb_ref: ext/pitr/pitr.go:209-217 (`app.OnBootstrap().BindFunc(a.onBootstrap)`,
//         `app.OnTerminate()...`, `exclude := func(e *core.BackupEvent) error {
//         e.Exclude = append(e.Exclude, DirName); return e.Next() };
//         app.OnBackupCreate().BindFunc(exclude);
//         app.OnBackupRestore().BindFunc(exclude)`).
//
// design intent (from the PocketBase source): the PITR extension owns a
// write-ahead directory and adds it to `e.Exclude` from both backup hooks, so
// neither a created archive nor a restore ever contains the PITR data. The
// hook mutates the event's exclude list in place and calls `e.Next()`.
//
// Ferrobase mapping: `on_backup_create` handlers receive a `BackupEvent` with
// the same `exclude` list and `exclude_entry()`; `App::backup_create_excludes`
// resolves the list before archiving and `App::create_backup` passes it to the
// backup manager, so a handler entry really removes the directory from the
// archive. The restore half of the Go extension is a pre-restore hook in
// PocketBase, while Ferrobase's `on_backup_restore` fires **after** the commit
// (documented deviation), so only the create-exclude list is observable and
// asserted here.
//
// deferred: the restore-time exclusion (no pre-restore event in Ferrobase).

use ferrobase_core::BackupEvent;

use crate::boot_with;

#[tokio::test]
async fn life_019_backup_create_hook_adds_pitr_to_the_exclude_list() {
    let app = boot_with(|hooks| {
        hooks.on_backup_create.bind(|event| {
            // `e.Exclude = append(e.Exclude, DirName); return e.Next()`
            event.exclude_entry("pitr");
            Box::pin(async move { Ok(()) })
        });
    })
    .await;

    // The PITR directory the extension protects.
    let pitr = app.app().config().data_dir.join("pitr");
    std::fs::create_dir_all(&pitr).expect("create the pitr directory");
    std::fs::write(pitr.join("wal.log"), b"pitr-writes").expect("write a pitr file");

    // The resolved event list starts from PocketBase's defaults and carries the
    // handler entry.
    let excludes = app.app().backup_create_excludes("nightly.zip").await;
    for default in BackupEvent::default_create_excludes() {
        assert!(
            excludes.contains(&default),
            "missing default exclude {default}"
        );
    }
    assert!(excludes.iter().any(|name| name == "pitr"), "{excludes:?}");

    // Creating the archive really leaves the directory out.
    let info = app
        .app()
        .create_backup(Some("nightly.zip"))
        .await
        .expect("create the backup archive");
    assert_eq!(info.key, "nightly.zip");

    let archive = app
        .app()
        .config()
        .data_dir
        .join("backups")
        .join("nightly.zip");
    let bytes = std::fs::read(&archive).expect("read the created archive");
    let names = String::from_utf8_lossy(&bytes);
    assert!(names.contains("data.db"), "the archive contains data.db");
    assert!(
        !names.contains("pitr/"),
        "the excluded PITR directory must not be archived"
    );

    // The hook ran through the same event the archive creation used: a fresh
    // resolve still contains the entry (the hook is not one-shot).
    assert!(
        app.app()
            .backup_create_excludes("another.zip")
            .await
            .iter()
            .any(|name| name == "pitr")
    );
}
