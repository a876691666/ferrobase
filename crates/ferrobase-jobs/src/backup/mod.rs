//! PocketBase-compatible backup creation, listing, deletion and restore.
//!
//! # Archive layout
//!
//! A backup is a zip archive whose entries are **relative to the `pb_data`
//! root** (no wrapping directory), with forward slashes:
//!
//! ```text
//! data.db
//! auxiliary.db
//! settings.json
//! storage/<collection-id>/<record-id>/<file>
//! ```
//!
//! The following entries are **never** archived (PocketBase's
//! `BackupEvent.Exclude` defaults plus the SQLite sidecars):
//!
//! | Excluded | Why |
//! |---|---|
//! | `backups/` | a backup must not contain backups |
//! | `.pb_temp_to_delete/` | scratch directory (`VACUUM INTO` targets, restores) |
//! | `.notify/` | runtime IPC files between PocketBase processes |
//! | `.autocert_cache/` | autocert certificates cache |
//! | `lost+found/` | filesystem recovery directory |
//! | `data.db-wal`, `data.db-shm`, `auxiliary.db-wal`, `auxiliary.db-shm` | recreated by SQLite |
//!
//! `data.db` is archived through `VACUUM INTO` when a live connection is
//! supplied ([`BackupManager::create_with_snapshot`]), which is what PocketBase
//! does; the plain [`BackupManager::create`] copies the file as-is (callers
//! should checkpoint WAL first).
//!
//! # Names
//!
//! PocketBase's `generateBackupName` produces
//! `pb_backup_<snake_case(appName)>_<YYYYMMDDHHMMSS>.zip` in **UTC**
//! (`@auto_pb_backup_<app>_<ts>.zip` for the cron). The API additionally
//! restricts user supplied names to `^[a-z0-9_-]+\.zip$` and 1-150 characters
//! — see [`is_valid_api_backup_name`].
//!
//! # Storage backends
//!
//! Backups are written to the local `pb_data/backups` directory by default.
//! [`BackupManager::with_s3`] switches to the configured S3 bucket root
//! (`settings.backups.s3.enabled`), mirroring PocketBase's
//! `App.NewBackupsFilesystem`:
//!
//! | Operation | Local | S3 |
//! |---|---|---|
//! | list | `read_dir` | `ListObjectsV2` with an empty prefix |
//! | create | temp zip + atomic rename | temp zip + `PUT Object` |
//! | download | file read | `GET Object` |
//! | delete | missing key errors | idempotent `DELETE` |
//! | retention | mtime sorted | `LastModified` sorted |
//!
//! Keys are stored verbatim at the bucket root — `pb_backup_<app>_<ts>.zip`
//! for manual backups and `@auto_pb_backup_<app>_<ts>.zip` for the cron — with
//! `Content-Type: application/zip` and PocketBase's `original-filename`
//! metadata. The `backups/` directory is still excluded from the archive when
//! it lives inside `pb_data`.
//!
//! # Restore strategy
//!
//! Restore works for both storage backends and follows PocketBase's
//! `core/backup_restore.go`:
//!
//! - **Local** backups are extracted straight from `pb_data/backups/<key>`.
//! - **S3** backups are first downloaded with `GET Object` into a temporary
//!   file inside `pb_data/.pb_temp_to_delete/` (streamed, never buffered in
//!   memory, bounded by [`RestoreOptions::max_download_bytes`]) and then
//!   restored from that local copy. The temporary archive is removed on every
//!   path — successful restore, download failure and extraction/swap failure.
//!
//! Restore is split into a non-destructive **stage** and a **commit**:
//!
//! 1. Stage: extract into `pb_data/.pb_temp_to_delete/pb_restore_<id>/` with
//!    entry validation (zip slip, symlinks) and require `data.db`
//!    ([`BackupManager::stage_restore_reserved`]). The live `pb_data` is only
//!    read, never modified.
//! 2. Commit: move the current `pb_data` content (excluding `backups/`,
//!    `.pb_temp_to_delete/`, `.autocert_cache/`, `lost+found/`) into
//!    `pb_data/.pb_temp_to_delete/old_pb_data_<id>/`, then move the extracted
//!    content into `pb_data` ([`BackupManager::commit_staged_restore`]).
//! 3. On any failure, undo the moves in reverse order.
//!
//! Step 2 is the same two-phase rename dance as PocketBase
//! (`osutils.MoveDirContent`), with a copy+remove fallback for entries that
//! live on another device (network mounts inside `pb_data`). Per-file
//! `rename(2)` is atomic, so a crash can leave the data directory split
//! between the two temp folders but never half-written files. The old
//! directory is reported so the caller can delete it (PocketBase deletes it on
//! the next bootstrap; [`BackupManager::cleanup_temp`] does the same).
//!
//! A download or extraction failure happens while staging, before anything is
//! moved, so the live `pb_data` is left untouched. The API answers `204`
//! first, logs the failure in the background and **does not restart** the
//! process, matching PocketBase's `RestoreBackup` (whose download/extract
//! errors also leave the server running). The process is only quiesced and
//! re-executed after a valid archive has been staged.

pub mod archive;
pub mod filesystem;

use std::fs::{self, File};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use chrono::{DateTime, Utc};
use rusqlite::Connection;
use serde::{Deserialize, Serialize};

use crate::datetime;
use crate::error::{JobsError, Result};
use gozip::GoZipWriter;

mod gozip;

pub use archive::{
    ExtractLimits, ExtractReport, add_dir_to_zip, add_file_to_zip, create_zip_from_dir,
    extract_zip, extract_zip_with_limits, is_excluded, safe_entry_path,
};
pub use filesystem::{
    BACKUP_CONTENT_TYPE, BackupBody, BackupFilesystem, LocalBackupFilesystem, OpenedBackup,
    S3BackupConfig, S3BackupFilesystem,
};

/// Name of the main SQLite database inside `pb_data`.
pub const DATA_DB_FILENAME: &str = "data.db";

/// Name of the auxiliary SQLite database (logs, ...) inside `pb_data`.
pub const AUX_DB_FILENAME: &str = "auxiliary.db";

/// Directory holding generated backups (inside `pb_data` by default).
pub const BACKUPS_DIR_NAME: &str = "backups";

/// Scratch directory removed on bootstrap and used for in-progress work.
pub const TEMP_DIR_NAME: &str = ".pb_temp_to_delete";

/// Runtime state directory shared between PocketBase processes.
pub const NOTIFY_DIR_NAME: &str = ".notify";

/// Autocert certificate cache directory.
pub const AUTOCERT_CACHE_DIR_NAME: &str = ".autocert_cache";

/// Filesystem recovery directory.
pub const LOST_FOUND_DIR_NAME: &str = "lost+found";

/// Prefix used by manually created backups (`pb_backup_<app>_<ts>.zip`).
pub const BACKUP_NAME_PREFIX: &str = "pb_backup_";

/// Prefix used by the automatic backup cron (`@auto_pb_backup_<app>_<ts>.zip`).
pub const AUTO_BACKUP_NAME_PREFIX: &str = "@auto_pb_backup_";

/// Default upper bound for downloading a remote (S3) backup archive during a
/// restore (20 GiB, the same allowance as [`ExtractLimits::UPLOAD`]).
///
/// The download is streamed, so the bound protects the `pb_data` volume rather
/// than memory. Raise it per call through
/// [`RestoreOptions::max_download_bytes`] for larger archives; `0` disables
/// the limit.
pub const MAX_BACKUP_DOWNLOAD_BYTES: u64 = 20 * 1024 * 1024 * 1024;

/// Default root entries excluded from a generated archive
/// (`core/backup_create.go`).
pub const CREATE_EXCLUDES: &[&str] = &[
    BACKUPS_DIR_NAME,
    TEMP_DIR_NAME,
    NOTIFY_DIR_NAME,
    AUTOCERT_CACHE_DIR_NAME,
    LOST_FOUND_DIR_NAME,
];

/// Default root entries excluded from a restore
/// (`core/backup_restore.go`; note that `.notify` is *not* excluded there).
pub const RESTORE_EXCLUDES: &[&str] = &[
    BACKUPS_DIR_NAME,
    TEMP_DIR_NAME,
    AUTOCERT_CACHE_DIR_NAME,
    LOST_FOUND_DIR_NAME,
];

/// Metadata of a backup file, matching `GET /api/backups` items
/// (`{"modified": "...", "key": "...", "size": 123}`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BackupFileInfo {
    /// Last modification time in PocketBase's date layout.
    #[serde(with = "crate::datetime::serde_pb_datetime")]
    pub modified: DateTime<Utc>,
    /// File name (never a path).
    pub key: String,
    /// Size in bytes.
    pub size: i64,
}

/// Options controlling a restore.
#[derive(Debug, Clone)]
pub struct RestoreOptions {
    /// Root entries that must not be replaced (defaults to
    /// [`RESTORE_EXCLUDES`]).
    pub exclude: Vec<String>,
    /// Require the archive to contain `data.db` (default `true`; PocketBase
    /// always validates this).
    pub require_data_db: bool,
    /// Extraction limits (default unlimited; use [`ExtractLimits::UPLOAD`] for
    /// user supplied archives).
    pub limits: ExtractLimits,
    /// Maximum number of bytes a remote (S3) archive may occupy when it is
    /// downloaded for the restore.
    ///
    /// Local restores read the archive in place and ignore this. `0` disables
    /// the limit. The default is [`MAX_BACKUP_DOWNLOAD_BYTES`].
    pub max_download_bytes: u64,
}

impl Default for RestoreOptions {
    fn default() -> Self {
        Self {
            exclude: RESTORE_EXCLUDES
                .iter()
                .map(|name| (*name).to_string())
                .collect(),
            require_data_db: true,
            limits: ExtractLimits::default(),
            max_download_bytes: MAX_BACKUP_DOWNLOAD_BYTES,
        }
    }
}

impl RestoreOptions {
    /// Options for restoring an archive uploaded by a user.
    pub fn uploaded() -> Self {
        Self {
            limits: ExtractLimits::UPLOAD,
            ..Self::default()
        }
    }
}

/// Result of a successful restore.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RestoreReport {
    /// Archive name that was restored.
    pub backup: String,
    /// Number of regular files restored.
    pub files_restored: usize,
    /// Number of directory entries restored.
    pub directories_restored: usize,
    /// Location of the previous `pb_data` content.
    ///
    /// PocketBase keeps it until the next bootstrap so that a failed process
    /// restart can still be reverted; delete it with
    /// [`BackupManager::cleanup_temp`].
    pub old_data_dir: Option<PathBuf>,
}

/// A fully downloaded, extracted and validated archive that has **not** been
/// swapped into `pb_data` yet.
///
/// Staging is deliberately separate from [`RestoreReport`] so the live restore
/// API can keep serving requests (with its database pools open) while a remote
/// archive is downloaded. Once the process quiesces, the staged content is
/// committed with [`BackupManager::commit_staged_restore`].
///
/// Dropping a staged restore removes its scratch directories in
/// `.pb_temp_to_delete`; committing keeps the old-data directory for the next
/// bootstrap, like PocketBase.
#[derive(Debug)]
pub struct StagedRestore {
    backup: String,
    staged: PathBuf,
    old_data: PathBuf,
    excludes: Vec<String>,
    files_restored: usize,
    directories_restored: usize,
    committed: bool,
}

impl StagedRestore {
    /// The archive name/key that a committed restore reports.
    #[must_use]
    pub fn backup(&self) -> &str {
        &self.backup
    }

    /// The extracted, validated content waiting in `.pb_temp_to_delete`.
    #[must_use]
    pub fn staged_dir(&self) -> &Path {
        &self.staged
    }
}

impl Drop for StagedRestore {
    fn drop(&mut self) {
        if !self.committed {
            let _ = fs::remove_dir_all(&self.staged);
            let _ = fs::remove_dir_all(&self.old_data);
        }
    }
}

/// Shared slot tracking the single active backup/restore operation.
///
/// PocketBase keeps this state in `app.Store()` under `@activeBackup`; sharing
/// one [`BackupActivity`] between the API handlers and the automatic backup
/// cron makes the "another backup/restore process has already been started"
/// guard process-wide instead of per-request.
///
/// Clones share the same slot. The slot is empty when no operation is running.
#[derive(Debug, Clone, Default)]
pub struct BackupActivity {
    active: Arc<Mutex<Option<String>>>,
}

impl BackupActivity {
    /// Creates an idle activity slot.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// The name of the operation currently in progress, if any.
    #[must_use]
    pub fn current(&self) -> Option<String> {
        self.active
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    /// Returns `true` when another backup/restore operation is running.
    #[must_use]
    pub fn is_busy(&self) -> bool {
        self.current().is_some()
    }

    /// Atomically reserves the slot for `name`.
    ///
    /// Returns [`JobsError::Busy`] when another operation holds it. The
    /// returned guard releases the slot when dropped.
    pub fn begin(&self, name: impl Into<String>) -> Result<ActiveOperation> {
        let mut slot = self
            .active
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());

        if let Some(active) = slot.as_ref() {
            return Err(JobsError::Busy(active.clone()));
        }
        *slot = Some(name.into());

        Ok(ActiveOperation {
            slot: Arc::clone(&self.active),
        })
    }
}

/// RAII guard for the single-active-operation slot.
///
/// The slot is released on drop, matching PocketBase's
/// `defer app.Store().Remove(StoreKeyActiveBackup)`.
#[derive(Debug)]
#[must_use = "the operation slot is released as soon as the guard is dropped"]
pub struct ActiveOperation {
    slot: Arc<Mutex<Option<String>>>,
}

impl Drop for ActiveOperation {
    fn drop(&mut self) {
        *self
            .slot
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
    }
}

/// Creates, lists, deletes and restores backups of a `pb_data` directory.
///
/// Clones share the same “active operation” slot, so a second backup/restore
/// started through any clone fails with [`JobsError::Busy`] (PocketBase's
/// `StoreKeyActiveBackup`).
///
/// ```no_run
/// # fn example() -> ferrobase_jobs::Result<()> {
/// use ferrobase_jobs::backup::BackupManager;
///
/// let manager = BackupManager::new("/tmp/pb_data").with_app_name("Acme");
/// let info = manager.create(Some("nightly.zip"))?;
/// println!("{} ({} bytes)", info.key, info.size);
/// # Ok(())
/// # }
/// ```
#[derive(Debug, Clone)]
pub struct BackupManager {
    data_dir: PathBuf,
    app_name: String,
    excludes: Vec<String>,
    activity: BackupActivity,
    filesystem: BackupFilesystem,
    restore_options: RestoreOptions,
}

impl BackupManager {
    /// Creates a manager for `data_dir` storing backups in `data_dir/backups`
    /// and using PocketBase's default app name (`Acme` → `acme`).
    pub fn new(data_dir: impl Into<PathBuf>) -> Self {
        let data_dir = data_dir.into();
        let backups_dir = data_dir.join(BACKUPS_DIR_NAME);
        Self {
            data_dir,
            app_name: "Acme".to_string(),
            excludes: CREATE_EXCLUDES
                .iter()
                .map(|name| (*name).to_string())
                .collect(),
            activity: BackupActivity::new(),
            filesystem: BackupFilesystem::local(backups_dir),
            restore_options: RestoreOptions::default(),
        }
    }

    /// Uses a different local backups directory.
    pub fn with_backups_dir(mut self, path: impl Into<PathBuf>) -> Self {
        self.filesystem = BackupFilesystem::local(path);
        self
    }

    /// Stores backups in the configured S3 bucket root instead of the local
    /// `pb_data/backups` directory (`settings.backups.s3.enabled`).
    ///
    /// Returns [`JobsError::BackupStorage`] when the S3 configuration is
    /// invalid, like PocketBase's `App.NewBackupsFilesystem`.
    pub fn with_s3(mut self, config: S3BackupConfig) -> Result<Self> {
        self.filesystem = BackupFilesystem::s3(config)?;
        Ok(self)
    }

    /// Replaces the backups filesystem explicitly.
    pub fn with_filesystem(mut self, filesystem: BackupFilesystem) -> Self {
        self.filesystem = filesystem;
        self
    }

    /// Sets the app name used by generated backup names
    /// (`Settings().Meta.AppName`).
    pub fn with_app_name(mut self, app_name: impl Into<String>) -> Self {
        self.app_name = app_name.into();
        self
    }

    /// Replaces the root exclusion list used while creating archives.
    pub fn with_excludes<I, S>(mut self, excludes: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.excludes = excludes.into_iter().map(Into::into).collect();
        self
    }

    /// Adds one root entry to the exclusion list.
    pub fn excluding(mut self, name: impl Into<String>) -> Self {
        self.excludes.push(name.into());
        self
    }

    /// Shares an operation slot with another manager.
    ///
    /// Use this to keep the single-active-operation guard process-wide, e.g.
    /// between `POST /api/backups`, `POST /api/backups/{key}/restore` and the
    /// automatic backup cron.
    pub fn with_activity(mut self, activity: BackupActivity) -> Self {
        self.activity = activity;
        self
    }

    /// The shared operation slot used by this manager.
    pub fn activity(&self) -> &BackupActivity {
        &self.activity
    }

    /// Replaces the restore options used by the convenience restore entry
    /// points ([`BackupManager::restore`],
    /// [`BackupManager::restore_reserved`] and
    /// [`BackupManager::stage_restore_reserved`]).
    ///
    /// The API layer sets this from the runtime config so an operator can raise
    /// the remote (S3) download cap without changing every call site. The
    /// `*_with` variants keep taking their own explicit options.
    pub fn with_restore_options(mut self, options: RestoreOptions) -> Self {
        self.restore_options = options;
        self
    }

    /// The restore options applied by the convenience restore entry points.
    pub fn restore_options(&self) -> &RestoreOptions {
        &self.restore_options
    }

    /// The managed `pb_data` directory.
    pub fn data_dir(&self) -> &Path {
        &self.data_dir
    }

    /// The local backups directory, or `None` when backups live in S3.
    pub fn backups_dir(&self) -> Option<&Path> {
        self.filesystem.local_root()
    }

    /// The active backups filesystem (local directory or S3 bucket root).
    pub fn filesystem(&self) -> &BackupFilesystem {
        &self.filesystem
    }

    /// Whether backups are stored in S3.
    pub fn is_s3(&self) -> bool {
        self.filesystem.is_remote()
    }

    /// The application name used by generated backup names.
    pub fn app_name(&self) -> &str {
        &self.app_name
    }

    /// The configured root exclusions.
    pub fn excludes(&self) -> &[String] {
        &self.excludes
    }

    /// The name of the backup/restore operation currently in progress, if any.
    pub fn active_operation(&self) -> Option<String> {
        self.activity.current()
    }

    /// Atomically reserves the single-operation slot for `name`.
    ///
    /// The backup/restore helpers below acquire the slot automatically. Call
    /// this directly only when an operation is started asynchronously and the
    /// reservation must cover the time before the work begins (the API's
    /// fire-and-forget restore does that to answer `204` only after the
    /// restore is guaranteed to be scheduled). Keep the returned guard alive
    /// for the whole operation and use [`BackupManager::restore_reserved`] to
    /// restore without trying to acquire the slot again.
    pub fn begin_operation(&self, name: &str) -> Result<ActiveOperation> {
        self.activity.begin(name)
    }

    /// Generates a backup name for the given prefix using the current UTC
    /// time: `<prefix><snake_app>_<YYYYMMDDHHMMSS>.zip`.
    pub fn generate_backup_name(&self, prefix: &str) -> String {
        self.generate_backup_name_at(prefix, datetime::now_millis())
    }

    /// Generates a backup name for an explicit instant (deterministic tests).
    pub fn generate_backup_name_at(&self, prefix: &str, now: DateTime<Utc>) -> String {
        let app = snake_case(&self.app_name);
        let app: String = app.chars().take(50).collect();
        format!(
            "{prefix}{app}_{}.zip",
            now.with_timezone(&Utc).format("%Y%m%d%H%M%S")
        )
    }

    /// Creates a backup of the data directory.
    ///
    /// When `name` is `None` (or empty) a name is generated with
    /// [`BACKUP_NAME_PREFIX`]. The archive is built in
    /// `pb_data/.pb_temp_to_delete/` and then stored through the configured
    /// filesystem: atomically renamed into `pb_data/backups` locally, or
    /// uploaded to the S3 bucket root when [`BackupManager::with_s3`] was used.
    ///
    /// This variant copies `data.db`/`auxiliary.db` as files. Prefer
    /// [`BackupManager::create_with_snapshot`] while the database is open.
    pub fn create(&self, name: Option<&str>) -> Result<BackupFileInfo> {
        self.create_internal(name, None)
    }

    /// Creates a backup using live `VACUUM INTO` snapshots of the databases.
    ///
    /// `data_db` is stored as the archive's `data.db` entry and, when provided,
    /// `aux_db` as `auxiliary.db` — exactly like PocketBase, which avoids
    /// archiving a WAL-mode database file without its `-wal` sidecar.
    pub fn create_with_snapshot(
        &self,
        name: Option<&str>,
        data_db: &Connection,
        aux_db: Option<&Connection>,
    ) -> Result<BackupFileInfo> {
        self.create_internal(name, Some((data_db, aux_db)))
    }

    fn create_internal(
        &self,
        name: Option<&str>,
        snapshots: Option<(&Connection, Option<&Connection>)>,
    ) -> Result<BackupFileInfo> {
        let name = match name {
            Some(value) if !value.trim().is_empty() => value.to_string(),
            _ => self.generate_backup_name(BACKUP_NAME_PREFIX),
        };
        validate_backup_name(&name)?;

        if !self.data_dir.is_dir() {
            return Err(JobsError::Io(io::Error::new(
                io::ErrorKind::NotFound,
                format!("data directory {} does not exist", self.data_dir.display()),
            )));
        }

        let _active = self.begin_operation(&name)?;

        let temp_dir = self.temp_dir();
        fs::create_dir_all(&temp_dir)?;

        let suffix = unique_suffix();
        let temp_zip = temp_dir.join(format!("pb_backup_{suffix}.zip"));

        if let Err(err) = self.build_archive(&temp_zip, &temp_dir, &suffix, snapshots) {
            let _ = fs::remove_file(&temp_zip);
            return Err(err);
        }

        // The archive is built locally (PocketBase also writes a temp zip inside
        // pb_data) and then handed to the backups filesystem: an atomic rename
        // for local backups, an S3 PUT at the bucket root otherwise.
        let info = self.filesystem.upload_file(&name, &temp_zip);
        let _ = fs::remove_file(&temp_zip);
        info
    }

    fn build_archive(
        &self,
        destination: &Path,
        temp_dir: &Path,
        suffix: &str,
        snapshots: Option<(&Connection, Option<&Connection>)>,
    ) -> Result<()> {
        let mut excludes = self.archive_excludes();
        let mut temporaries: Vec<PathBuf> = Vec::new();

        // Create the database snapshots first: their paths do not depend on
        // the chosen ZIP writer.
        let mut snapshot_entries: Vec<(&'static str, PathBuf)> = Vec::new();
        if let Some((data_db, aux_db)) = snapshots {
            for name in [DATA_DB_FILENAME, AUX_DB_FILENAME] {
                excludes.push(name.to_string());
                for sidecar in ["-wal", "-shm"] {
                    excludes.push(format!("{name}{sidecar}"));
                }
            }

            let data_snapshot = temp_dir.join(format!("{DATA_DB_FILENAME}.{suffix}"));
            vacuum_into(data_db, &data_snapshot)?;
            temporaries.push(data_snapshot.clone());
            snapshot_entries.push((DATA_DB_FILENAME, data_snapshot));

            match aux_db {
                Some(aux_db) => {
                    let aux_snapshot = temp_dir.join(format!("{AUX_DB_FILENAME}.{suffix}"));
                    vacuum_into(aux_db, &aux_snapshot)?;
                    temporaries.push(aux_snapshot.clone());
                    snapshot_entries.push((AUX_DB_FILENAME, aux_snapshot));
                }
                None => excludes.push(AUX_DB_FILENAME.to_string()),
            }

            // Go runs a manual `wal_checkpoint(TRUNCATE)` on the non-concurrent
            // data and auxiliary connections after both `VACUUM INTO`
            // snapshots, so the frames written during them are transferred to
            // the main database files and the WAL does not accumulate
            // (`core/backup_create.go`). Errors are ignored there as well:
            // some drivers do not support the pragma. This keeps the on-disk
            // side-file state after a backup identical to PocketBase's
            // (data.db-wal truncated to 0), which matters to backup tooling
            // that inspects `pb_data` directly.
            let _ = data_db.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);");
            if let Some(aux_db) = aux_db {
                let _ = aux_db.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);");
            }
        } else {
            for name in [DATA_DB_FILENAME, AUX_DB_FILENAME] {
                excludes.push(format!("{name}-wal"));
                excludes.push(format!("{name}-shm"));
            }
        }

        // Go's `archive/zip` writer streams entries (flag 3 + data
        // descriptor) and switches to its zip64 layout for entries/archives at
        // the 32-bit limits. `GoZipWriter` reproduces both layouts, so the
        // backup path never falls back to a different ZIP implementation.
        let file = File::create(destination)?;
        let mut writer = GoZipWriter::new(file);
        let built = (|| -> Result<()> {
            for (name, path) in &snapshot_entries {
                writer.add_path(name, path)?;
            }
            writer.add_dir(&self.data_dir, &excludes)
        })();
        let finished = writer.finish().map(|_| ());

        for temporary in &temporaries {
            let _ = fs::remove_file(temporary);
        }

        built?;
        finished?;
        Ok(())
    }

    /// Root exclusions used for archive creation, always including the backups
    /// directory (when it is inside the data directory) and the temp directory.
    fn archive_excludes(&self) -> Vec<String> {
        let mut excludes = self.excludes.clone();

        if let Some(backups_dir) = self.filesystem.local_root()
            && let Ok(relative) = backups_dir.strip_prefix(&self.data_dir)
        {
            let relative = relative.to_string_lossy().replace('\\', "/");
            if !relative.is_empty() {
                excludes.push(relative);
            }
        }
        excludes.push(TEMP_DIR_NAME.to_string());

        excludes.sort();
        excludes.dedup();
        excludes
    }

    /// Lists the backup files, sorted by key (name) ascending.
    ///
    /// A missing local backups directory yields an empty list; an S3 listing
    /// returns the objects at the bucket root, like PocketBase's
    /// `fsys.List("")`.
    pub fn list(&self) -> Result<Vec<BackupFileInfo>> {
        self.filesystem.list()
    }

    /// Lists the backup files whose key starts with `prefix`, sorted by key
    /// ascending.
    ///
    /// PocketBase uses a prefix listing for its auto-backup retention
    /// (`fsys.List("@auto_pb_backup_")`).
    pub fn list_with_prefix(&self, prefix: &str) -> Result<Vec<BackupFileInfo>> {
        let mut files = self.list()?;
        files.retain(|info| info.key.starts_with(prefix));
        Ok(files)
    }

    /// Deletes the oldest backups with `prefix`, keeping the `max_keep` most
    /// recently modified ones.
    ///
    /// This is PocketBase's `Settings.Backups.CronMaxKeep` behavior
    /// (`core/backup.go`): `max_keep == 0` means "no limit" and removes
    /// nothing. Returns the deleted keys.
    pub fn prune_backups(&self, prefix: &str, max_keep: usize) -> Result<Vec<String>> {
        if max_keep == 0 {
            return Ok(Vec::new());
        }

        let mut files = self.list_with_prefix(prefix)?;
        if files.len() <= max_keep {
            return Ok(Vec::new());
        }

        // Newest first; the key is the tie-breaker for equal mtimes (names
        // embed the UTC timestamp).
        files.sort_by(|a, b| b.modified.cmp(&a.modified).then_with(|| b.key.cmp(&a.key)));

        let mut deleted = Vec::new();
        for info in files.into_iter().skip(max_keep) {
            self.delete(&info.key)?;
            deleted.push(info.key);
        }

        Ok(deleted)
    }

    /// [`BackupManager::prune_backups`] for automatically generated backups
    /// (`@auto_pb_backup_*`).
    pub fn prune_auto_backups(&self, max_keep: usize) -> Result<Vec<String>> {
        self.prune_backups(AUTO_BACKUP_NAME_PREFIX, max_keep)
    }

    /// Returns the metadata of one backup.
    pub fn stat(&self, key: &str) -> Result<BackupFileInfo> {
        self.filesystem.stat(key)
    }

    /// Returns the absolute path of a backup, validating the key.
    ///
    /// Uses [`validate_backup_key`] so any file living in the backups
    /// directory can be addressed (PocketBase lists them all), while still
    /// refusing path separators and `..`.
    ///
    /// S3-backed managers have no local path; use
    /// [`BackupManager::download`] instead.
    pub fn path(&self, key: &str) -> Result<PathBuf> {
        validate_backup_key(key)?;
        match self.filesystem.local_root() {
            Some(root) => Ok(root.join(key)),
            None => Err(JobsError::BackupStorage(
                "S3 backups have no local path; use BackupManager::download".to_owned(),
            )),
        }
    }

    /// Returns whether a backup with the given key exists.
    pub fn exists(&self, key: &str) -> bool {
        self.filesystem.exists(key).unwrap_or(false)
    }

    /// Uploads a backup archive (used by `POST /api/backups/upload`).
    ///
    /// Unlike [`BackupManager::create`] this accepts arbitrary keys (PocketBase
    /// stores the uploaded original name); only path traversal is rejected.
    pub fn upload(&self, key: &str, data: &[u8]) -> Result<BackupFileInfo> {
        self.filesystem.upload(key, data)
    }

    /// Downloads a backup archive (local read or S3 `GET Object`).
    pub fn download(&self, key: &str) -> Result<Vec<u8>> {
        self.filesystem.download(key)
    }

    /// Downloads a backup archive together with its metadata.
    ///
    /// Mirrors Go's `fsys.GetReader`: the returned info carries the blob's
    /// modification time and size, which the download endpoint uses for
    /// `Last-Modified` and conditional/range requests.
    pub fn download_with_info(&self, key: &str) -> Result<(BackupFileInfo, Vec<u8>)> {
        self.filesystem.download_with_info(key)
    }

    /// Opens a backup archive for streaming together with its metadata.
    ///
    /// Both backends return a seekable body, so a download can stream the
    /// archive (and seek for `Range` requests) without buffering it: a file
    /// handle for local backups and a streamed ranged `GET Object` for S3.
    pub fn open(&self, key: &str) -> Result<OpenedBackup> {
        self.filesystem.open(key)
    }

    /// [`BackupManager::open`] starting at a byte offset.
    ///
    /// The S3 backend issues a single `Range: bytes=<offset>-` GET, so a range
    /// download does not transfer the leading bytes.
    pub fn open_range(&self, key: &str, offset: u64) -> Result<OpenedBackup> {
        self.filesystem.open_range(key, offset)
    }

    /// Downloads a backup archive to `destination`.
    pub fn download_to(&self, key: &str, destination: &Path) -> Result<BackupFileInfo> {
        self.filesystem.download_to(key, destination)
    }

    /// Deletes a backup.
    ///
    /// Missing local backups return [`JobsError::BackupNotFound`] (PocketBase
    /// answers `400` in that case); S3 deletes are idempotent. The API layer
    /// must additionally reject the currently active backup (see
    /// [`BackupManager::active_operation`]).
    pub fn delete(&self, key: &str) -> Result<()> {
        self.filesystem.delete(key)
    }

    /// Restores the backup `key`.
    pub fn restore(&self, key: &str) -> Result<RestoreReport> {
        self.restore_with(key, &self.restore_options)
    }

    /// Restores the backup `key` with explicit options.
    ///
    /// The archive is first fully downloaded (S3), extracted and validated by
    /// [`BackupManager::stage_restore_reserved`], and only then does
    /// [`BackupManager::commit_staged_restore`] move the live `pb_data`
    /// content aside. A download or extraction failure therefore happens
    /// before anything is moved and leaves the live data directory untouched.
    ///
    /// The operation slot is acquired for the whole restore; use
    /// [`BackupManager::restore_reserved_with`] when the caller already holds
    /// it.
    pub fn restore_with(&self, key: &str, options: &RestoreOptions) -> Result<RestoreReport> {
        validate_backup_key(key)?;
        let _active = self.begin_operation(key)?;
        self.restore_validated(key, options)
    }

    /// Restores the backup `key` assuming the caller already reserved the
    /// operation slot with [`BackupManager::begin_operation`].
    ///
    /// This is what the API uses when it performs the whole restore in one
    /// background task; the split stage/commit entry points are used by the
    /// live restore, which must keep serving while the archive is downloaded.
    pub fn restore_reserved(&self, key: &str) -> Result<RestoreReport> {
        self.restore_reserved_with(key, &self.restore_options)
    }

    /// [`BackupManager::restore_reserved`] with explicit options.
    pub fn restore_reserved_with(
        &self,
        key: &str,
        options: &RestoreOptions,
    ) -> Result<RestoreReport> {
        validate_backup_key(key)?;
        self.restore_validated(key, options)
    }

    /// Downloads, extracts and validates the backup `key` **without touching
    /// the live data directory**.
    ///
    /// This is the first half of a restore, split out for the live restore
    /// endpoint: a failure while staging (S3 `GET Object` error, invalid zip,
    /// missing `data.db`, ...) leaves the process fully usable, so the API can
    /// keep serving instead of restarting. The caller must already hold the
    /// operation slot with [`BackupManager::begin_operation`] and should call
    /// [`BackupManager::commit_staged_restore`] after quiescing the database.
    ///
    /// The archive content is placed in `pb_data/.pb_temp_to_delete`, which is
    /// excluded from the swap; dropping an uncommitted [`StagedRestore`]
    /// removes its scratch directories.
    pub fn stage_restore_reserved(&self, key: &str) -> Result<StagedRestore> {
        self.stage_restore_reserved_with(key, &self.restore_options)
    }

    /// [`BackupManager::stage_restore_reserved`] with explicit options.
    pub fn stage_restore_reserved_with(
        &self,
        key: &str,
        options: &RestoreOptions,
    ) -> Result<StagedRestore> {
        validate_backup_key(key)?;
        self.stage_validated(key, options)
    }

    /// Restore body shared by both full-restore public entry points; the
    /// caller owns the operation slot.
    fn restore_validated(&self, key: &str, options: &RestoreOptions) -> Result<RestoreReport> {
        let staged = self.stage_validated(key, options)?;
        self.commit_staged_restore(staged)
    }

    /// Stages the local or remote archive depending on the backups filesystem.
    fn stage_validated(&self, key: &str, options: &RestoreOptions) -> Result<StagedRestore> {
        if self.filesystem.is_remote() {
            return self.stage_remote(key, options);
        }

        let path = self.path(key)?;
        if !path.is_file() {
            return Err(JobsError::BackupNotFound(key.to_string()));
        }
        self.stage_archive(&path, key, options)
    }

    /// Downloads an S3 archive to a temporary local file and stages it.
    ///
    /// The key is validated up front (same rules as list/delete) and existence
    /// is decided with the backups filesystem's `stat` (S3 `HEAD Object`), not
    /// by resolving a local path. Nothing in `pb_data` is moved until the
    /// complete archive has been downloaded and extracted, so a download
    /// failure leaves the live data directory untouched.
    fn stage_remote(&self, key: &str, options: &RestoreOptions) -> Result<StagedRestore> {
        if !self.data_dir.is_dir() {
            return Err(JobsError::Io(io::Error::new(
                io::ErrorKind::NotFound,
                format!("data directory {} does not exist", self.data_dir.display()),
            )));
        }

        // S3 stat semantics: a missing or unreadable key is reported before any
        // download and maps to PocketBase's "missing or invalid backup file".
        let stat = self.filesystem.stat(key)?;
        let limit = if options.max_download_bytes == 0 {
            u64::MAX
        } else {
            options.max_download_bytes
        };
        if u64::try_from(stat.size).unwrap_or(u64::MAX) > limit {
            return Err(JobsError::BackupStorage(format!(
                "backup {key:?} is {} bytes, which exceeds the {limit} bytes restore download limit",
                stat.size
            )));
        }

        let temp_root = self.temp_dir();
        fs::create_dir_all(&temp_root)?;
        let temp_zip = temp_root.join(format!("pb_restore_zip_{}.zip", unique_suffix()));

        let staged =
            match self
                .filesystem
                .download_to_bounded(key, &temp_zip, options.max_download_bytes)
            {
                Ok(_) => self.stage_archive(&temp_zip, key, options),
                Err(error) => Err(error),
            };

        // Remove the temporary archive once it has been extracted (or the
        // download failed). The staged content lives in its own directory, so
        // the zip file is not needed by the commit step. A process restart
        // also removes the whole `.pb_temp_to_delete` directory on bootstrap.
        match fs::remove_file(&temp_zip) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => tracing::warn!(
                path = %temp_zip.display(),
                %error,
                "failed to remove the temporary backup restore archive"
            ),
        }

        staged
    }

    /// Restores an arbitrary zip archive (e.g. an uploaded backup).
    ///
    /// PocketBase refuses restores on Windows because the database files stay
    /// locked; this implementation attempts the swap and reports the
    /// underlying I/O error instead (the internal copy+remove fallback
    /// still fails on locked files).
    pub fn restore_archive(
        &self,
        zip_path: &Path,
        options: &RestoreOptions,
    ) -> Result<RestoreReport> {
        let display = zip_path.display().to_string();
        if !zip_path.is_file() {
            return Err(JobsError::BackupNotFound(display));
        }

        let backup_name = zip_path
            .file_name()
            .map(|name| name.to_string_lossy().to_string())
            .unwrap_or_else(|| display.clone());

        let _active = self.begin_operation(&backup_name)?;

        let staged = self.stage_archive(zip_path, &backup_name, options)?;
        self.commit_staged_restore(staged)
    }

    /// Extracts and validates an archive into the scratch directory.
    ///
    /// `backup_name` is the user-facing archive name reported in the result
    /// (the S3 key for remote backups, the file name for local ones). This is
    /// the non-destructive half of the restore: the live `pb_data` is only
    /// read (`is_dir`), never modified.
    fn stage_archive(
        &self,
        zip_path: &Path,
        backup_name: &str,
        options: &RestoreOptions,
    ) -> Result<StagedRestore> {
        let display = zip_path.display().to_string();
        if !self.data_dir.is_dir() {
            return Err(JobsError::Io(io::Error::new(
                io::ErrorKind::NotFound,
                format!("data directory {} does not exist", self.data_dir.display()),
            )));
        }

        let temp_root = self.temp_dir();
        fs::create_dir_all(&temp_root)?;
        let suffix = unique_suffix();
        let staged = temp_root.join(format!("pb_restore_{suffix}"));
        let old_data = temp_root.join(format!("old_pb_data_{suffix}"));
        fs::create_dir_all(&staged)?;
        fs::create_dir_all(&old_data)?;

        let cleanup = |staged: &Path, old_data: &Path| {
            let _ = fs::remove_dir_all(staged);
            let _ = fs::remove_dir_all(old_data);
        };

        let extraction = match archive::extract_zip_with_limits(zip_path, &staged, options.limits) {
            Ok(report) => report,
            Err(err) => {
                cleanup(&staged, &old_data);
                return Err(err);
            }
        };

        if options.require_data_db && !staged.join(DATA_DB_FILENAME).is_file() {
            cleanup(&staged, &old_data);
            return Err(JobsError::InvalidArchive(
                display,
                format!("{DATA_DB_FILENAME} file is missing or invalid"),
            ));
        }

        Ok(StagedRestore {
            backup: backup_name.to_owned(),
            staged,
            old_data,
            excludes: options.exclude.clone(),
            files_restored: extraction.files,
            directories_restored: extraction.directories,
            committed: false,
        })
    }

    /// Commits a [`StagedRestore`] by swapping the extracted content into
    /// `pb_data`.
    ///
    /// Call this **after** quiescing the database pools (the live restore
    /// endpoint does): the two-phase move renames the current content aside
    /// and moves the staged content in, reverting on error. On success the old
    /// data directory is returned in [`RestoreReport::old_data_dir`] and kept
    /// for the next bootstrap; on failure everything is cleaned up and the
    /// previous content restored.
    pub fn commit_staged_restore(&self, mut staged: StagedRestore) -> Result<RestoreReport> {
        let mut moves: Vec<(PathBuf, PathBuf)> = Vec::new();
        if let Err(err) = self.swap_into_place(
            &staged.staged,
            &staged.old_data,
            &staged.excludes,
            &mut moves,
        ) {
            undo_moves(&mut moves);
            let _ = fs::remove_dir_all(&staged.staged);
            let _ = fs::remove_dir_all(&staged.old_data);
            staged.committed = true;
            return Err(err);
        }

        // The staged directory should only contain entries we deliberately
        // skipped (for example a `backups/` tree smuggled in from a foreign
        // archive); the old data directory is kept for the caller to remove.
        let _ = fs::remove_dir_all(&staged.staged);
        staged.committed = true;

        Ok(RestoreReport {
            backup: staged.backup.clone(),
            files_restored: staged.files_restored,
            directories_restored: staged.directories_restored,
            old_data_dir: Some(staged.old_data.clone()),
        })
    }

    /// Two-phase move of `pb_data` content: current -> `old`, staged -> current.
    ///
    /// Every completed move is appended to `moves` so failures can be undone in
    /// reverse order.
    fn swap_into_place(
        &self,
        staged: &Path,
        old_data: &Path,
        excludes: &[String],
        moves: &mut Vec<(PathBuf, PathBuf)>,
    ) -> Result<()> {
        for entry in sorted_entries(&self.data_dir)? {
            let name = file_name_of(&entry)?;
            if is_excluded(&name, excludes) {
                continue;
            }
            let destination = old_data.join(&name);
            move_path(&entry, &destination)?;
            moves.push((entry, destination));
        }

        for entry in sorted_entries(staged)? {
            let name = file_name_of(&entry)?;
            if is_excluded(&name, excludes) {
                continue;
            }
            let destination = self.data_dir.join(&name);
            if destination.exists() {
                // A leftover that survived the exclusions (e.g. a symlink that
                // was not moved); replace it so the restore is authoritative.
                remove_path(&destination)?;
            }
            move_path(&entry, &destination)?;
            moves.push((entry, destination));
        }

        Ok(())
    }

    /// The `pb_data/.pb_temp_to_delete` scratch directory.
    pub fn temp_dir(&self) -> PathBuf {
        self.data_dir.join(TEMP_DIR_NAME)
    }

    /// Removes the scratch directory, including backups left behind by an
    /// interrupted restore. Call on bootstrap, like PocketBase does.
    pub fn cleanup_temp(&self) -> Result<()> {
        let temp_dir = self.temp_dir();
        if temp_dir.exists() {
            fs::remove_dir_all(&temp_dir)?;
        }
        Ok(())
    }
}

/// Validates a backup key used by read/delete/restore operations.
///
/// The key must be a plain file name: no path separators, no `.`/`..`, no NUL
/// bytes, at most 255 characters. The extension is not constrained because
/// PocketBase's backups filesystem lists and deletes whatever lives in the
/// directory (only *creation* is restricted to `.zip`).
pub fn validate_backup_key(name: &str) -> Result<()> {
    let reject = |reason: &str| {
        Err(JobsError::InvalidBackupName(
            name.to_string(),
            reason.into(),
        ))
    };

    if name.is_empty() {
        return reject("must not be empty");
    }
    if name.len() > 255 {
        return reject("must be at most 255 characters");
    }
    if name.contains('/') || name.contains('\\') {
        return reject("must not contain path separators");
    }
    if name.contains('\0') {
        return reject("must not contain NUL bytes");
    }
    if name == "." || name == ".." {
        return reject("must not be a relative directory reference");
    }

    Ok(())
}

/// Validates a name used to **create** a backup archive.
///
/// In addition to [`validate_backup_key`], the name must end in `.zip` with a
/// non-empty stem (PocketBase only publishes zip archives).
pub fn validate_backup_name(name: &str) -> Result<()> {
    validate_backup_key(name)?;

    if !name.ends_with(".zip") || name.len() == ".zip".len() {
        return Err(JobsError::InvalidBackupName(
            name.to_string(),
            "must be a non-empty name ending with .zip".into(),
        ));
    }

    Ok(())
}

/// Validates a name submitted to `POST /api/backups`
/// (`^[a-z0-9_-]+\.zip$`, 1-150 characters, matching `backupCreateForm`).
pub fn is_valid_api_backup_name(name: &str) -> bool {
    if name.len() < 5 || name.len() > 150 || !name.ends_with(".zip") {
        return false;
    }

    let stem = &name[..name.len() - ".zip".len()];
    !stem.is_empty()
        && stem
            .chars()
            .all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == '_' || ch == '-')
}

/// Converts an application name to the `snake_case` form PocketBase uses for
/// backup names (`inflector.Snakecase`); consecutive capitals are kept together
/// (`"PB Server"` → `"pb_server"`).
pub fn snake_case(value: &str) -> String {
    let mut result = String::with_capacity(value.len() + 4);
    let mut previous: Option<char> = None;
    let mut pending_separator = false;

    for ch in value.chars() {
        if ch.is_alphanumeric() {
            if pending_separator && !result.is_empty() {
                result.push('_');
            }
            if ch.is_uppercase()
                && previous
                    .map(|prev| prev.is_lowercase() || prev.is_ascii_digit())
                    .unwrap_or(false)
            {
                result.push('_');
            }
            for lower in ch.to_lowercase() {
                result.push(lower);
            }
            previous = Some(ch);
            pending_separator = false;
        } else {
            pending_separator = true;
            previous = None;
        }
    }

    while result.ends_with('_') {
        result.pop();
    }

    result
}

/// Returns a process-unique suffix for temp file names.
fn unique_suffix() -> String {
    static COUNTER: AtomicU64 = AtomicU64::new(0);

    let counter = COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_nanos() as u64)
        .unwrap_or(0);
    let mixed = nanos ^ (nanos >> 17) ^ counter.wrapping_mul(0x9E37_79B9_7F4A_7C15);

    format!("{}-{mixed:x}{counter:x}", std::process::id())
}

/// Runs `VACUUM INTO` to get a consistent copy of an open database.
fn vacuum_into(connection: &Connection, destination: &Path) -> Result<()> {
    if destination.exists() {
        fs::remove_file(destination)?;
    }

    let escaped = destination.to_string_lossy().replace('\'', "''");
    connection.execute_batch(&format!("VACUUM INTO '{escaped}'"))?;
    Ok(())
}

/// Atomically replaces `destination` with `source` when the platform allows it.
fn replace_file(source: &Path, destination: &Path) -> Result<()> {
    if let Some(parent) = destination.parent() {
        fs::create_dir_all(parent)?;
    }

    #[cfg(windows)]
    if destination.exists() {
        // Windows refuses to rename over an existing file.
        fs::remove_file(destination)?;
    }

    fs::rename(source, destination)?;
    Ok(())
}

/// Sorted directory entries (deterministic archive/traversal order).
fn sorted_entries(directory: &Path) -> Result<Vec<PathBuf>> {
    let mut entries: Vec<PathBuf> = fs::read_dir(directory)?
        .map(|entry| entry.map(|entry| entry.path()))
        .collect::<io::Result<_>>()?;
    entries.sort();
    Ok(entries)
}

/// Returns the final component of a path as a string.
fn file_name_of(path: &Path) -> Result<String> {
    path.file_name()
        .map(|name| name.to_string_lossy().to_string())
        .ok_or_else(|| {
            JobsError::InvalidArchive(path.display().to_string(), "missing file name".into())
        })
}

/// Moves a file or directory, falling back to copy+remove across devices.
fn move_path(source: &Path, destination: &Path) -> Result<()> {
    if let Some(parent) = destination.parent() {
        fs::create_dir_all(parent)?;
    }

    match fs::rename(source, destination) {
        Ok(()) => Ok(()),
        Err(rename_error) => {
            // Cross-device moves (network mounts inside pb_data) cannot be
            // renamed; copy recursively and delete the source.
            match copy_recursive(source, destination).and_then(|()| remove_path(source)) {
                Ok(()) => Ok(()),
                Err(_) => Err(rename_error.into()),
            }
        }
    }
}

fn copy_recursive(source: &Path, destination: &Path) -> Result<()> {
    let metadata = fs::symlink_metadata(source)?;
    if metadata.is_dir() {
        fs::create_dir_all(destination)?;
        for entry in sorted_entries(source)? {
            let name = entry.file_name().ok_or_else(|| {
                JobsError::InvalidArchive(entry.display().to_string(), "missing file name".into())
            })?;
            copy_recursive(&entry, &destination.join(name))?;
        }
    } else if metadata.is_file() {
        if let Some(parent) = destination.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::copy(source, destination)?;
    }
    Ok(())
}

fn remove_path(path: &Path) -> Result<()> {
    let metadata = fs::symlink_metadata(path)?;
    if metadata.is_dir() {
        fs::remove_dir_all(path)?;
    } else {
        fs::remove_file(path)?;
    }
    Ok(())
}

/// Reverts completed moves in reverse order.
fn undo_moves(moves: &mut Vec<(PathBuf, PathBuf)>) {
    for (original, moved) in moves.drain(..).rev() {
        if let Err(err) = move_path(&moved, &original) {
            tracing::error!(
                original = %original.display(),
                moved = %moved.display(),
                error = %err,
                "failed to revert a backup restore move"
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snake_case_matches_go_inflector_examples() {
        assert_eq!(snake_case("Acme"), "acme");
        assert_eq!(snake_case("My App"), "my_app");
        assert_eq!(snake_case("MyApp"), "my_app");
        assert_eq!(snake_case("AppName2"), "app_name2");
        assert_eq!(snake_case("PB Server"), "pb_server");
        assert_eq!(snake_case("  trailing  "), "trailing");
        assert_eq!(snake_case(""), "");
    }

    #[test]
    fn generated_names_match_pocketbase_format() {
        let manager = BackupManager::new("/tmp/pb_data").with_app_name("My App");
        let at = chrono::TimeZone::with_ymd_and_hms(&Utc, 2026, 1, 2, 3, 4, 5).unwrap();
        assert_eq!(
            manager.generate_backup_name_at(BACKUP_NAME_PREFIX, at),
            "pb_backup_my_app_20260102030405.zip"
        );
        assert_eq!(
            manager.generate_backup_name_at(AUTO_BACKUP_NAME_PREFIX, at),
            "@auto_pb_backup_my_app_20260102030405.zip"
        );

        // Names longer than 50 app-name characters are truncated.
        let manager = BackupManager::new("/tmp/pb_data").with_app_name("a".repeat(80));
        let name = manager.generate_backup_name_at(BACKUP_NAME_PREFIX, at);
        assert_eq!(name.len(), "pb_backup_".len() + 50 + 1 + 14 + ".zip".len());
    }

    #[test]
    fn validates_library_and_api_names() {
        for valid in [
            "pb_backup_acme_20260102030405.zip",
            "a.zip",
            "@auto_pb_backup_x.zip",
        ] {
            assert!(validate_backup_name(valid).is_ok(), "{valid:?}");
        }
        for invalid in [
            "",
            "../evil.zip",
            "a/b.zip",
            "a\\b.zip",
            "noext",
            ".zip",
            "..",
        ] {
            assert!(validate_backup_name(invalid).is_err(), "{invalid:?}");
        }

        // Read/delete keys allow any extension (the backups directory may hold
        // arbitrary files); only creation insists on `.zip`.
        assert!(validate_backup_key("notes.txt").is_ok());
        assert!(validate_backup_name("notes.txt").is_err());
        assert!(validate_backup_key("../notes.txt").is_err());
        assert!(validate_backup_key("a/b").is_err());

        assert!(is_valid_api_backup_name("nightly.zip"));
        assert!(is_valid_api_backup_name(
            "pb_backup_acme_20260102030405.zip"
        ));
        assert!(!is_valid_api_backup_name("Nightly.zip"), "uppercase");
        assert!(!is_valid_api_backup_name("@auto.zip"), "at sign");
        assert!(!is_valid_api_backup_name("a b.zip"), "space");
        assert!(!is_valid_api_backup_name("nightly"), "missing extension");
        assert!(!is_valid_api_backup_name(""), "empty");
        assert!(
            !is_valid_api_backup_name(&format!("{}.zip", "a".repeat(151))),
            "too long"
        );
    }

    #[test]
    fn active_operation_prevents_concurrent_work() {
        let manager = BackupManager::new("/tmp/pb_data");
        let guard = manager.begin_operation("one.zip").unwrap();
        assert_eq!(manager.active_operation().as_deref(), Some("one.zip"));

        let clone = manager.clone();
        assert!(matches!(
            clone.begin_operation("two.zip"),
            Err(JobsError::Busy(name)) if name == "one.zip"
        ));

        drop(guard);
        assert_eq!(manager.active_operation(), None);
        assert!(manager.begin_operation("two.zip").is_ok());
    }

    #[test]
    fn default_excludes_match_pocketbase() {
        assert_eq!(
            CREATE_EXCLUDES,
            &[
                "backups",
                ".pb_temp_to_delete",
                ".notify",
                ".autocert_cache",
                "lost+found"
            ]
        );
        assert_eq!(
            RESTORE_EXCLUDES,
            &[
                "backups",
                ".pb_temp_to_delete",
                ".autocert_cache",
                "lost+found"
            ]
        );
    }
}
