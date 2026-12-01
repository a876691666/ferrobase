//! End-to-end backup/restore tests over the public API.
//!
//! Every test builds a throwaway `pb_data` directory with `tempfile`, so no
//! test touches the repository or the network.

use std::fs::{self, File};
use std::io::Write;
use std::path::Path;

use base64::Engine;
use chrono::{Datelike, Timelike};
use ferrobase_jobs::JobsError;
use ferrobase_jobs::backup::{
    AUTO_BACKUP_NAME_PREFIX, BackupActivity, BackupManager, RestoreOptions, create_zip_from_dir,
    validate_backup_name,
};
use md5::{Digest, Md5};
use tempfile::TempDir;
use zip::CompressionMethod;
use zip::write::SimpleFileOptions;
use zip::{ZipArchive, ZipWriter};

/// Builds a `pb_data`-like directory with the usual runtime directories.
fn sample_data_dir() -> TempDir {
    let temp = tempfile::tempdir().unwrap();
    let data = temp.path();

    fs::create_dir_all(data.join("storage/abc123")).unwrap();
    fs::create_dir_all(data.join("backups")).unwrap();
    fs::create_dir_all(data.join(".pb_temp_to_delete")).unwrap();
    fs::create_dir_all(data.join(".notify")).unwrap();
    fs::create_dir_all(data.join("lost+found")).unwrap();

    fs::write(data.join("data.db"), b"v1").unwrap();
    fs::write(data.join("data.db-wal"), b"wal").unwrap();
    fs::write(data.join("data.db-shm"), b"shm").unwrap();
    fs::write(data.join("auxiliary.db"), b"aux").unwrap();
    fs::write(data.join("settings.json"), br#"{"meta":{}}"#).unwrap();
    fs::write(data.join("storage/abc123/photo.png"), b"png-bytes").unwrap();
    fs::write(data.join("backups/old.zip"), b"old-backup").unwrap();
    fs::write(data.join(".notify/state.json"), b"{}").unwrap();
    fs::write(data.join("lost+found/orphan"), b"?").unwrap();
    fs::write(data.join(".pb_temp_to_delete/scratch"), b"scratch").unwrap();

    temp
}

fn zip_entry_names(path: &Path) -> Vec<String> {
    let file = File::open(path).unwrap();
    let mut archive = ZipArchive::new(file).unwrap();
    (0..archive.len())
        .map(|index| archive.by_index(index).unwrap().name().to_string())
        .collect()
}

/// Writes a hand-crafted archive with the given entries.
fn write_archive(path: &Path, entries: &[(&str, &[u8])]) {
    let file = File::create(path).unwrap();
    let mut writer = ZipWriter::new(file);
    for (name, content) in entries {
        writer
            .start_file(*name, SimpleFileOptions::default())
            .unwrap();
        writer.write_all(content).unwrap();
    }
    writer.finish().unwrap();
}

#[test]
fn create_archives_data_excludes_runtime_dirs_and_sqlite_sidecars() {
    let temp = sample_data_dir();
    let manager = BackupManager::new(temp.path()).with_app_name("Acme");

    let info = manager.create(Some("manual.zip")).unwrap();
    assert_eq!(info.key, "manual.zip");
    assert!(info.size > 0);
    assert!(info.modified.timestamp() > 0);

    let names = zip_entry_names(&manager.path("manual.zip").unwrap());

    // Data files are archived relative to the pb_data root.
    for expected in [
        "data.db",
        "auxiliary.db",
        "settings.json",
        "storage/abc123/photo.png",
    ] {
        assert!(
            names.contains(&expected.to_string()),
            "{expected} missing from {names:?}"
        );
    }

    // Excluded: backups, temp, notify, autocert, lost+found and db sidecars.
    for unexpected_prefix in ["backups/", ".pb_temp_to_delete/", ".notify/", "lost+found/"] {
        assert!(
            !names.iter().any(|name| name.starts_with(unexpected_prefix)),
            "{unexpected_prefix} leaked into {names:?}"
        );
    }
    for sidecar in [
        "data.db-wal",
        "data.db-shm",
        "auxiliary.db-wal",
        "auxiliary.db-shm",
    ] {
        assert!(!names.contains(&sidecar.to_string()), "{sidecar} leaked");
    }

    // No wrapping directory and forward slashes only.
    assert!(names.iter().all(|name| !name.starts_with("./")));
    assert!(names.iter().all(|name| !name.contains('\\')));
}

#[test]
fn create_generates_pocketbase_style_names() {
    let temp = sample_data_dir();
    let manager = BackupManager::new(temp.path()).with_app_name("My Blog");

    let info = manager.create(None).unwrap();
    assert!(
        info.key.starts_with("pb_backup_my_blog_"),
        "unexpected key {}",
        info.key
    );
    assert!(info.key.ends_with(".zip"));
    let stamp = &info.key["pb_backup_my_blog_".len()..info.key.len() - 4];
    assert_eq!(stamp.len(), 14, "timestamp stamp: {stamp}");
    assert!(stamp.chars().all(|ch| ch.is_ascii_digit()));

    // Autobackup prefix (used by the backup cron) keeps the @ and is accepted
    // by the library but not by the API name validator.
    let auto = manager.generate_backup_name(AUTO_BACKUP_NAME_PREFIX);
    assert!(auto.starts_with("@auto_pb_backup_my_blog_"));
    assert_eq!(manager.create(Some(&auto)).unwrap().key, auto);
    assert!(!ferrobase_jobs::backup::is_valid_api_backup_name(&auto));
    assert!(ferrobase_jobs::backup::is_valid_api_backup_name(&info.key));
}

#[test]
fn create_replaces_existing_archive_atomically() {
    let temp = sample_data_dir();
    let manager = BackupManager::new(temp.path());

    let first = manager.create(Some("same.zip")).unwrap();
    fs::write(temp.path().join("data.db"), b"v2").unwrap();
    let second = manager.create(Some("same.zip")).unwrap();

    assert_eq!(first.key, second.key);
    let entries = manager.list().unwrap();
    assert_eq!(
        entries.iter().filter(|info| info.key == "same.zip").count(),
        1,
        "must replace, not duplicate"
    );

    // The replaced archive contains the latest content.
    let file = File::open(manager.path("same.zip").unwrap()).unwrap();
    let mut archive = ZipArchive::new(file).unwrap();
    let mut data_db = archive.by_name("data.db").unwrap();
    let mut content = Vec::new();
    std::io::copy(&mut data_db, &mut content).unwrap();
    assert_eq!(content, b"v2");

    // The scratch directory keeps temporary archives out of the final path.
    let leftovers: Vec<_> = fs::read_dir(manager.temp_dir())
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().to_string())
        .collect();
    assert!(
        leftovers.iter().all(|name| !name.starts_with("pb_backup_")),
        "temp zip was not cleaned: {leftovers:?}"
    );
}

#[test]
fn create_with_live_database_snapshot_stores_a_queryable_copy() {
    let temp = sample_data_dir();
    let data_db = temp.path().join("data.db");
    fs::remove_file(&data_db).unwrap();

    {
        let connection = rusqlite::Connection::open(&data_db).unwrap();
        connection
            .execute_batch(
                "PRAGMA journal_mode = WAL;
                 CREATE TABLE items (id TEXT PRIMARY KEY, name TEXT);
                 INSERT INTO items VALUES ('one', 'first');",
            )
            .unwrap();
    }

    let connection = rusqlite::Connection::open(&data_db).unwrap();
    // Put a committed row in the WAL so the post-backup checkpoint has
    // something to transfer (and the precondition is observable).
    connection
        .execute("INSERT INTO items VALUES ('two', 'second')", [])
        .unwrap();
    let wal_path = std::path::PathBuf::from(format!("{}-wal", data_db.display()));
    assert!(
        fs::metadata(&wal_path).map(|meta| meta.len()).unwrap_or(0) > 0,
        "precondition: the write must be in the WAL"
    );

    let manager = BackupManager::new(temp.path());
    manager
        .create_with_snapshot(Some("snapshot.zip"), &connection, None)
        .unwrap();
    // Go truncates the WAL after both `VACUUM INTO` snapshots
    // (`core/backup_create.go`); the live side-file state must match.
    assert_eq!(
        fs::metadata(&wal_path).map(|meta| meta.len()).unwrap_or(0),
        0,
        "the backup must wal_checkpoint(TRUNCATE) the live database"
    );
    drop(connection);

    // Extract `data.db` from the archive and query it.
    let archive_path = manager.path("snapshot.zip").unwrap();
    let file = File::open(&archive_path).unwrap();
    let mut archive = ZipArchive::new(file).unwrap();
    assert!(
        archive.by_name("data.db-wal").is_err(),
        "WAL must not be archived next to a VACUUM INTO copy"
    );

    let extracted = temp.path().join("extracted.db");
    {
        let mut entry = archive.by_name("data.db").unwrap();
        let mut output = File::create(&extracted).unwrap();
        std::io::copy(&mut entry, &mut output).unwrap();
    }

    let extracted = rusqlite::Connection::open(&extracted).unwrap();
    let name: String = extracted
        .query_row("SELECT name FROM items WHERE id = 'one'", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(name, "first");
}

#[test]
fn list_stat_delete_and_name_validation() {
    let temp = sample_data_dir();
    let manager = BackupManager::new(temp.path());

    manager.create(Some("b.zip")).unwrap();
    manager.create(Some("a.zip")).unwrap();

    let listed = manager.list().unwrap();
    let mut keys: Vec<&str> = listed.iter().map(|info| info.key.as_str()).collect();
    keys.sort_unstable();
    assert_eq!(
        keys,
        vec!["a.zip", "b.zip", "old.zip"],
        "list must include every backup file, sorted by key"
    );

    assert!(manager.exists("a.zip"));
    assert_eq!(manager.stat("a.zip").unwrap().size, listed[0].size);

    manager.delete("a.zip").unwrap();
    assert!(!manager.exists("a.zip"));
    assert!(matches!(
        manager.delete("a.zip"),
        Err(JobsError::BackupNotFound(_))
    ));
    assert!(matches!(
        manager.stat("missing.zip"),
        Err(JobsError::BackupNotFound(_))
    ));

    // Non-zip files that appear in the backups directory can be addressed too
    // (PocketBase deletes whatever key the backups filesystem reports).
    fs::write(temp.path().join("backups/notes.txt"), b"x").unwrap();
    manager.delete("notes.txt").unwrap();
    assert!(!temp.path().join("backups/notes.txt").exists());

    // Path traversal attempts never reach the filesystem.
    for invalid in ["../a.zip", "sub/a.zip", "a\\b.zip", ".."] {
        assert!(
            validate_backup_name(invalid).is_err(),
            "{invalid:?} should be rejected"
        );
        assert!(matches!(
            manager.delete(invalid),
            Err(JobsError::InvalidBackupName(_, _))
        ));
    }
}

#[test]
fn restore_round_trip_recovers_the_backed_up_state() {
    let temp = sample_data_dir();
    let manager = BackupManager::new(temp.path());

    manager.create(Some("t1.zip")).unwrap();

    // Mutate: change the database, delete a file, add a new file.
    fs::write(temp.path().join("data.db"), b"mutated").unwrap();
    fs::write(temp.path().join("settings.json"), b"mutated-settings").unwrap();
    fs::remove_file(temp.path().join("storage/abc123/photo.png")).unwrap();
    fs::write(temp.path().join("storage/new.txt"), b"new").unwrap();

    let report = manager.restore("t1.zip").unwrap();
    assert_eq!(report.backup, "t1.zip");
    assert!(
        report.files_restored >= 4,
        "files: {}",
        report.files_restored
    );

    assert_eq!(fs::read(temp.path().join("data.db")).unwrap(), b"v1");
    assert_eq!(
        fs::read(temp.path().join("settings.json")).unwrap(),
        br#"{"meta":{}}"#
    );
    assert_eq!(
        fs::read(temp.path().join("storage/abc123/photo.png")).unwrap(),
        b"png-bytes"
    );
    assert!(
        !temp.path().join("storage/new.txt").exists(),
        "files created after the backup must disappear"
    );

    // The previous state is preserved for rollback and the backups dir survived.
    let old_data_dir = report.old_data_dir.expect("old data dir");
    assert_eq!(fs::read(old_data_dir.join("data.db")).unwrap(), b"mutated");
    assert!(temp.path().join("backups/t1.zip").is_file());

    manager.cleanup_temp().unwrap();
    assert!(!old_data_dir.exists());
    assert!(!manager.temp_dir().exists());
}

#[test]
fn stage_restore_does_not_touch_live_data_and_commit_swaps_it() {
    let temp = sample_data_dir();
    let manager = BackupManager::new(temp.path());
    manager.create(Some("t1.zip")).unwrap();

    fs::write(temp.path().join("data.db"), b"mutated").unwrap();
    fs::write(temp.path().join("later.txt"), b"later").unwrap();

    let guard = manager.begin_operation("t1.zip").unwrap();
    let staged = manager.stage_restore_reserved("t1.zip").unwrap();
    assert_eq!(staged.backup(), "t1.zip");
    assert!(staged.staged_dir().join("data.db").is_file());

    // Staging only reads the live data directory; the download/extract phase
    // can fail without forcing a restart, so it must not modify it.
    assert_eq!(fs::read(temp.path().join("data.db")).unwrap(), b"mutated");
    assert!(temp.path().join("later.txt").is_file());

    // Dropping an uncommitted staged restore cleans up its scratch dirs.
    let staged_dir = staged.staged_dir().to_path_buf();
    drop(staged);
    assert!(!staged_dir.exists(), "uncommitted stage was not cleaned");
    assert_eq!(fs::read(temp.path().join("data.db")).unwrap(), b"mutated");

    let staged = manager.stage_restore_reserved("t1.zip").unwrap();
    let report = manager.commit_staged_restore(staged).unwrap();
    assert_eq!(report.backup, "t1.zip");
    assert_eq!(fs::read(temp.path().join("data.db")).unwrap(), b"v1");
    assert!(
        !temp.path().join("later.txt").exists(),
        "commit must replace the live content"
    );
    drop(guard);
}

#[test]
fn stage_restore_failure_leaves_data_untouched_and_no_scratch() {
    let temp = sample_data_dir();
    let manager = BackupManager::new(temp.path());
    fs::write(temp.path().join("backups/broken.zip"), b"not a zip archive").unwrap();

    let guard = manager.begin_operation("broken.zip").unwrap();
    let error = manager.stage_restore_reserved("broken.zip").unwrap_err();
    assert!(matches!(error, JobsError::Zip(_)), "unexpected: {error:?}");
    drop(guard);

    // The live data is intact and the staged/rollback directories are gone.
    assert_eq!(fs::read(temp.path().join("data.db")).unwrap(), b"v1");
    let leftovers: Vec<String> = fs::read_dir(manager.temp_dir())
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().to_string())
        .collect();
    assert!(
        !leftovers
            .iter()
            .any(|name| name.starts_with("pb_restore_") || name.starts_with("old_pb_data_")),
        "scratch directories survived a staging failure: {leftovers:?}"
    );
}

#[test]
fn restore_reserved_uses_a_pre_reserved_slot() {
    let temp = sample_data_dir();
    let activity = BackupActivity::new();
    // The API and the automatic backup cron share one slot in production.
    let api = BackupManager::new(temp.path()).with_activity(activity.clone());
    let cron = BackupManager::new(temp.path()).with_activity(activity);

    api.create(Some("t1.zip")).unwrap();
    fs::write(temp.path().join("data.db"), b"mutated").unwrap();

    let guard = api.begin_operation("t1.zip").unwrap();
    assert_eq!(cron.active_operation().as_deref(), Some("t1.zip"));
    assert!(matches!(
        cron.begin_operation("other.zip"),
        Err(JobsError::Busy(_))
    ));

    // `restore_reserved` assumes the slot is already held and must not fail
    // with `Busy` against its own reservation.
    let report = api.restore_reserved("t1.zip").unwrap();
    assert_eq!(report.backup, "t1.zip");
    assert_eq!(fs::read(temp.path().join("data.db")).unwrap(), b"v1");

    drop(guard);
    assert!(cron.active_operation().is_none());
}

#[test]
fn restore_rejects_zip_slip_and_leaves_data_untouched() {
    let temp = sample_data_dir();
    let manager = BackupManager::new(temp.path());

    let archive_path = temp.path().join("evil.zip");
    write_archive(
        &archive_path,
        &[
            ("data.db", b"evil"),
            ("../escaped.txt", b"pwned"),
            ("storage/../../escaped2.txt", b"pwned"),
        ],
    );

    let err = manager
        .restore_archive(&archive_path, &RestoreOptions::default())
        .unwrap_err();
    assert!(matches!(err, JobsError::PathTraversal(_)), "got {err:?}");

    assert!(!temp.path().join("escaped.txt").exists());
    assert!(!temp.path().parent().unwrap().join("escaped.txt").exists());
    assert!(
        !temp.path().parent().unwrap().join("escaped2.txt").exists(),
        "no file may escape the extraction root"
    );
    // Nothing was swapped: the live data directory is intact.
    assert_eq!(fs::read(temp.path().join("data.db")).unwrap(), b"v1");
}

#[test]
fn restore_requires_a_data_db_entry() {
    let temp = sample_data_dir();
    let manager = BackupManager::new(temp.path());

    let archive_path = temp.path().join("nodatabase.zip");
    write_archive(&archive_path, &[("settings.json", b"{}")]);

    let err = manager
        .restore_archive(&archive_path, &RestoreOptions::default())
        .unwrap_err();
    assert!(
        matches!(err, JobsError::InvalidArchive(_, _)),
        "got {err:?}"
    );
    assert_eq!(fs::read(temp.path().join("data.db")).unwrap(), b"v1");

    // `require_data_db: false` allows extracting a data-less archive.
    let options = RestoreOptions {
        require_data_db: false,
        ..RestoreOptions::default()
    };
    // Without data.db the old database is moved away, so this "restore" is
    // destructive — but it must not fail.
    let report = manager.restore_archive(&archive_path, &options).unwrap();
    assert_eq!(report.files_restored, 1);
}

#[test]
fn restore_skips_excluded_entries_from_foreign_archives() {
    let temp = sample_data_dir();
    let manager = BackupManager::new(temp.path());

    let archive_path = temp.path().join("foreign.zip");
    write_archive(
        &archive_path,
        &[
            ("data.db", b"restored"),
            ("storage/restored.txt", b"ok"),
            ("backups/injected.zip", b"should be ignored"),
        ],
    );

    manager
        .restore_archive(&archive_path, &RestoreOptions::default())
        .unwrap();

    assert_eq!(fs::read(temp.path().join("data.db")).unwrap(), b"restored");
    assert!(temp.path().join("storage/restored.txt").is_file());
    assert!(
        !temp.path().join("backups/injected.zip").exists(),
        "an archive must never be able to write into backups/"
    );
    assert!(
        temp.path().join("backups/old.zip").is_file(),
        "the live backups directory must be preserved"
    );

    manager.cleanup_temp().unwrap();
}

#[test]
fn restore_handles_uploaded_archives_with_limits() {
    let temp = sample_data_dir();
    let manager = BackupManager::new(temp.path());

    // Uploaded archives are stored outside pb_data (they are not part of the
    // data directory that the restore swaps).
    let uploads = tempfile::tempdir().unwrap();
    let archive_path = uploads.path().join("upload.zip");
    write_archive(
        &archive_path,
        &[("data.db", b"uploaded"), ("storage/file.txt", b"x")],
    );

    // Restoring from an arbitrary path works (the upload endpoint flow).
    let report = manager
        .restore_archive(&archive_path, &RestoreOptions::uploaded())
        .unwrap();
    assert_eq!(fs::read(temp.path().join("data.db")).unwrap(), b"uploaded");
    assert!(report.files_restored >= 2);

    // A too-small entry limit rejects the archive before touching pb_data.
    fs::write(temp.path().join("data.db"), b"keep-me").unwrap();
    let limited = RestoreOptions {
        limits: ferrobase_jobs::backup::ExtractLimits {
            max_entries: 1,
            max_total_bytes: 0,
        },
        ..RestoreOptions::default()
    };
    let err = manager
        .restore_archive(&archive_path, &limited)
        .unwrap_err();
    assert!(
        matches!(err, JobsError::InvalidArchive(_, _)),
        "got {err:?}"
    );
    assert_eq!(fs::read(temp.path().join("data.db")).unwrap(), b"keep-me");
}

#[test]
fn restore_unknown_backup_is_reported() {
    let temp = sample_data_dir();
    let manager = BackupManager::new(temp.path());

    assert!(matches!(
        manager.restore("nope.zip"),
        Err(JobsError::BackupNotFound(_))
    ));
}

#[test]
fn prune_auto_backups_keeps_only_the_newest_n() {
    let temp = sample_data_dir();
    let manager = BackupManager::new(temp.path());

    // Four automatic backups with distinct (embedded) timestamps + a manual one.
    for second in 1..=4 {
        let name = format!("{AUTO_BACKUP_NAME_PREFIX}acme_2026010100000{second}.zip");
        manager.create(Some(&name)).unwrap();
    }
    manager.create(Some("manual.zip")).unwrap();

    let auto = manager.list_with_prefix(AUTO_BACKUP_NAME_PREFIX).unwrap();
    assert_eq!(auto.len(), 4);

    // CronMaxKeep = 2 -> the two oldest auto backups are removed.
    let deleted = manager.prune_auto_backups(2).unwrap();
    assert_eq!(deleted.len(), 2);
    let remaining: Vec<String> = manager
        .list_with_prefix(AUTO_BACKUP_NAME_PREFIX)
        .unwrap()
        .into_iter()
        .map(|info| info.key)
        .collect();
    assert_eq!(remaining.len(), 2);
    assert!(remaining[0].ends_with("000003.zip"));
    assert!(remaining[1].ends_with("000004.zip"));

    // Manual backups are never touched by the auto-backup retention.
    assert!(manager.exists("manual.zip"));

    // max_keep = 0 means "no limit" in PocketBase.
    assert!(manager.prune_auto_backups(0).unwrap().is_empty());
    assert_eq!(
        manager
            .list_with_prefix(AUTO_BACKUP_NAME_PREFIX)
            .unwrap()
            .len(),
        2
    );
}

#[test]
fn archive_helper_is_usable_standalone() {
    let temp = tempfile::tempdir().unwrap();
    let source = temp.path().join("src");
    fs::create_dir_all(source.join("nested")).unwrap();
    fs::write(source.join("a.txt"), b"a").unwrap();
    fs::write(source.join("nested/b.txt"), b"b").unwrap();

    let zip_path = temp.path().join("out.zip");
    create_zip_from_dir(&source, &zip_path, &[]).unwrap();
    let mut names = zip_entry_names(&zip_path);
    names.sort();
    assert_eq!(names, vec!["a.txt", "nested/b.txt"]);
}

/// Reads one extra field (`header id` + length + payload) from a zip entry.
fn extra_field<R: std::io::Read>(entry: &zip::read::ZipFile<'_, R>, id: u16) -> Option<Vec<u8>> {
    let data = entry.extra_data()?;
    let mut offset = 0usize;
    while offset + 4 <= data.len() {
        let header = u16::from_le_bytes([data[offset], data[offset + 1]]);
        let length = u16::from_le_bytes([data[offset + 2], data[offset + 3]]) as usize;
        offset += 4;
        if offset + length > data.len() {
            return None;
        }
        if header == id {
            return Some(data[offset..offset + length].to_vec());
        }
        offset += length;
    }
    None
}

#[test]
fn create_archives_types_declaration_and_storage_attrs_in_walk_order() {
    let temp = tempfile::tempdir().unwrap();
    let data = temp.path();
    fs::create_dir_all(data.join("storage/abc123")).unwrap();
    fs::create_dir_all(data.join("backups")).unwrap();

    // Real SQLite databases: `create_with_snapshot` is the API path and, like
    // Go, writes them first (data.db, then auxiliary.db) before walking the
    // rest of the tree.
    let data_db = rusqlite::Connection::open(data.join("data.db")).unwrap();
    let aux_db = rusqlite::Connection::open(data.join("auxiliary.db")).unwrap();
    fs::write(data.join("settings.json"), br#"{"meta":{}}"#).unwrap();
    fs::write(data.join("storage/abc123/photo.png"), b"png-bytes").unwrap();
    // Storage blobs carry a `.attrs` sidecar, which is archived next to them.
    fs::write(
        data.join("storage/abc123/photo.png.attrs"),
        br#"{"user.content_type":"image/png"}"#,
    )
    .unwrap();
    // PocketBase's jsvm plugin writes this on bootstrap, so it is part of
    // `pb_data` and of every backup.
    fs::write(
        data.join("types.d.ts"),
        b"// 1795832344\n// GENERATED CODE - DO NOT MODIFY BY HAND\n",
    )
    .unwrap();

    let manager = BackupManager::new(data);
    manager
        .create_with_snapshot(Some("walk.zip"), &data_db, Some(&aux_db))
        .unwrap();

    let names = zip_entry_names(&manager.path("walk.zip").unwrap());
    assert_eq!(
        names,
        vec![
            "data.db",
            "auxiliary.db",
            "settings.json",
            "storage/abc123/photo.png",
            "storage/abc123/photo.png.attrs",
            "types.d.ts",
        ],
        "entries follow Go's walk order: snapshots first, then the sorted tree"
    );

    // Go's `archive/zip` writer streams every entry: the local header sets the
    // data-descriptor flag and the sizes follow the deflate stream.
    let bytes = fs::read(manager.path("walk.zip").unwrap()).unwrap();
    assert_eq!(&bytes[0..4], b"PK\x03\x04");
    let flags = u16::from_le_bytes([bytes[6], bytes[7]]);
    assert_eq!(
        flags & 0x0008,
        0x0008,
        "Go sets the streaming data-descriptor flag"
    );
    assert!(
        bytes.windows(4).any(|window| window == b"PK\x07\x08"),
        "Go writes a data descriptor after each compressed entry"
    );
}

#[test]
fn local_backups_write_a_go_compatible_attrs_sidecar() {
    let temp = tempfile::tempdir().unwrap();
    fs::write(temp.path().join("data.db"), b"database").unwrap();
    let manager = BackupManager::new(temp.path());
    manager.create(Some("manual.zip")).unwrap();

    let zip = fs::read(manager.path("manual.zip").unwrap()).unwrap();
    let digest = base64::engine::general_purpose::STANDARD.encode(Md5::digest(&zip));
    let expected = format!(
        "{{\"user.cache_control\":\"\",\
         \"user.content_disposition\":\"\",\
         \"user.content_encoding\":\"\",\
         \"user.content_language\":\"\",\
         \"user.content_type\":\"application/zip\",\
         \"user.metadata\":{{\"original-filename\":\"manual.zip\"}},\
         \"md5\":\"{digest}\"}}"
    );
    let attrs = temp.path().join("backups/manual.zip.attrs");
    assert_eq!(fs::read_to_string(&attrs).unwrap(), expected);

    // The sidecar never shows up as a separate backup.
    let keys: Vec<String> = manager
        .list()
        .unwrap()
        .into_iter()
        .map(|info| info.key)
        .collect();
    assert_eq!(keys, vec!["manual.zip"]);

    // Deleting the archive removes its sidecar too.
    manager.delete("manual.zip").unwrap();
    assert!(!attrs.exists());

    // Uploaded (in-memory) archives get the same treatment.
    manager.upload("uploaded.zip", b"PK\x03\x04").unwrap();
    assert!(temp.path().join("backups/uploaded.zip.attrs").is_file());
    let keys: Vec<String> = manager
        .list()
        .unwrap()
        .into_iter()
        .map(|info| info.key)
        .collect();
    assert_eq!(keys, vec!["uploaded.zip"]);
}

#[test]
fn zip_entries_use_utc_dos_time_and_extended_timestamp_extra() {
    let temp = tempfile::tempdir().unwrap();
    fs::write(temp.path().join("data.db"), vec![b'x'; 16 * 1024]).unwrap();

    let expected: chrono::DateTime<chrono::Utc> = fs::metadata(temp.path().join("data.db"))
        .unwrap()
        .modified()
        .unwrap()
        .into();

    let manager = BackupManager::new(temp.path());
    manager.create(Some("time.zip")).unwrap();

    let file = File::open(manager.path("time.zip").unwrap()).unwrap();
    let mut archive = ZipArchive::new(file).unwrap();
    let entry = archive.by_name("data.db").unwrap();

    assert_eq!(entry.compression(), CompressionMethod::Deflated);
    assert!(
        entry.compressed_size() < entry.size(),
        "deflate must actually compress the entry"
    );

    // Go writes the DOS fields in UTC (its writer normalizes `Modified`), so a
    // backup made in Asia/Shanghai still stores 12:xx, not 20:xx.
    let dos = entry.last_modified().expect("DOS timestamp");
    assert_eq!(
        (dos.year(), dos.month(), dos.day(), dos.hour(), dos.minute()),
        (
            expected.year() as u16,
            expected.month() as u8,
            expected.day() as u8,
            expected.hour() as u8,
            expected.minute() as u8,
        ),
        "DOS date/time must use the UTC wall clock"
    );
    assert!(
        dos.second().abs_diff(expected.second() as u8) <= 1,
        "DOS time has 2-second granularity"
    );

    // The Info-ZIP extended-timestamp field carries the same instant, which is
    // what makes `unzip`/`zipinfo` render local time for Go and Rust alike.
    let extra = extra_field(&entry, 0x5455).expect("0x5455 extended timestamp field");
    assert_eq!(extra.len(), 5);
    assert_eq!(extra[0], 0x01, "only the modification time is present");
    let unix = u32::from_le_bytes([extra[1], extra[2], extra[3], extra[4]]);
    assert_eq!(i64::from(unix), expected.timestamp());
}
