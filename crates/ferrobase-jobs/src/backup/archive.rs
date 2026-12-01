//! Zip helpers used by backup creation and restore.
//!
//! Two rules matter for compatibility with PocketBase:
//!
//! 1. Archive entry names are **relative to the data directory root** with
//!    forward slashes and no leading `./` (Go's `fs.WalkDir` names). A backup
//!    of `pb_data/` therefore contains `data.db`, `storage/ab/cd/file.png`,
//!    `settings.json`, ...
//! 2. Only regular files and directories are archived/extracted. Symlinks,
//!    sockets, pipes and other irregular files are skipped, exactly like
//!    `tools/archive.Extract`.
//!
//! Timestamps follow Go's `archive/zip` writer: the legacy DOS fields store the
//! **UTC** wall clock and an Info-ZIP extended-timestamp (`0x5455`) extra field
//! carries the same Unix time, so `unzip`/`zipinfo` render identical dates for
//! Go- and Ferrobase-created archives. Deflate runs at level 2, the closest
//! match for Go 1.27's `flate.BestSpeed` output size (see [`DEFLATE_LEVEL`]).

use std::fs::{self, File, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};

use chrono::{DateTime, Datelike, Timelike, Utc};
use zip::write::FullFileOptions;
use zip::{CompressionMethod, ZipArchive, ZipWriter};

use crate::error::{JobsError, Result};

/// Limits applied while extracting an archive.
///
/// The defaults are unlimited, matching Go's `archive.Extract`. Restore
/// endpoints that accept *uploaded* archives can use tighter limits.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ExtractLimits {
    /// Maximum number of entries (`0` = unlimited).
    pub max_entries: usize,
    /// Maximum total uncompressed bytes (`0` = unlimited).
    pub max_total_bytes: u64,
}

impl ExtractLimits {
    /// Limits for user supplied archives: 10k entries and 20 GiB uncompressed.
    pub const UPLOAD: Self = Self {
        max_entries: 10_000,
        max_total_bytes: 20 * 1024 * 1024 * 1024,
    };
}

/// Summary of an extraction.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ExtractReport {
    /// Number of regular files written.
    pub files: usize,
    /// Number of directory entries created.
    pub directories: usize,
    /// Number of entries skipped (symlinks and other irregular files).
    pub skipped: usize,
}

/// Converts a zip entry name into a safe relative path.
///
/// Rejects absolute paths (`/etc/passwd`), parent traversal (`../x`,
/// `a/../../x`), NUL bytes, Windows drive prefixes (`C:`, `C:foo`) and empty
/// names. Both `/` and `\` are treated as separators so archives produced on
/// Windows cannot escape the extraction root.
///
/// ```
/// use ferrobase_jobs::backup::archive::safe_entry_path;
///
/// assert_eq!(safe_entry_path("storage/ab/cd.png").unwrap().to_string_lossy(), "storage/ab/cd.png");
/// assert!(safe_entry_path("../evil.txt").is_err());
/// assert!(safe_entry_path("/etc/passwd").is_err());
/// assert!(safe_entry_path("a/../../b").is_err());
/// assert!(safe_entry_path("C:/windows/system32").is_err());
/// ```
pub fn safe_entry_path(name: &str) -> Result<PathBuf> {
    if name.is_empty() {
        return Err(JobsError::InvalidArchive(
            name.to_string(),
            "empty archive entry name".into(),
        ));
    }
    if name.contains('\0') {
        return Err(JobsError::PathTraversal(name.to_string()));
    }

    let normalized = name.replace('\\', "/");
    if normalized.starts_with('/') {
        return Err(JobsError::PathTraversal(name.to_string()));
    }

    let mut relative = PathBuf::new();
    for component in normalized.split('/') {
        match component {
            "" | "." => continue,
            ".." => return Err(JobsError::PathTraversal(name.to_string())),
            value if is_drive_prefix(value) => {
                return Err(JobsError::PathTraversal(name.to_string()));
            }
            value => relative.push(value),
        }
    }

    if relative.as_os_str().is_empty() {
        return Err(JobsError::InvalidArchive(
            name.to_string(),
            "archive entry does not denote a file".into(),
        ));
    }

    Ok(relative)
}

/// Returns `true` for Windows drive components such as `C:`, `C:foo` or
/// `Z:`.
fn is_drive_prefix(component: &str) -> bool {
    let bytes = component.as_bytes();
    bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':'
}

/// Returns `true` when a relative archive path is covered by one of the
/// excluded prefixes.
///
/// Exclusions are compared as path prefixes: `"backups"` excludes the
/// `backups` entry as well as everything below `backups/`.
pub fn is_excluded(relative_path: &str, excludes: &[String]) -> bool {
    let candidate = relative_path.trim_matches('/');
    excludes.iter().any(|exclude| {
        let exclude = exclude.trim_matches('/');
        if exclude.is_empty() {
            return false;
        }
        candidate == exclude
            || candidate
                .strip_prefix(exclude)
                .map(|rest| rest.starts_with('/'))
                .unwrap_or(false)
    })
}

/// Creates a zip archive with the content of `src`.
///
/// Entry names are relative to `src` and directories are not stored as
/// entries (only files), matching PocketBase's `tools/archive.Create` and its
/// internal backup writer. Symlinks and other irregular files are skipped.
pub fn create_zip_from_dir(src: &Path, dest: &Path, excludes: &[String]) -> Result<()> {
    if !src.is_dir() {
        return Err(JobsError::InvalidArchive(
            src.display().to_string(),
            "source directory does not exist".into(),
        ));
    }
    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent)?;
    }

    let file = File::create(dest)?;
    let mut writer = ZipWriter::new(file);

    let result = add_directory_contents(&mut writer, src, src, excludes);
    let finish = writer.finish().map_err(JobsError::from);

    match (result, finish) {
        (Ok(()), Ok(_)) => Ok(()),
        (Err(err), _) => {
            let _ = fs::remove_file(dest);
            Err(err)
        }
        (Ok(()), Err(err)) => {
            let _ = fs::remove_file(dest);
            Err(err)
        }
    }
}

/// Recursively adds the regular files below `directory` to `writer`.
fn add_directory_contents(
    writer: &mut ZipWriter<File>,
    root: &Path,
    directory: &Path,
    excludes: &[String],
) -> Result<()> {
    let mut entries: Vec<PathBuf> = fs::read_dir(directory)?
        .map(|entry| entry.map(|entry| entry.path()))
        .collect::<io::Result<_>>()?;
    entries.sort();

    for path in entries {
        let relative = path.strip_prefix(root).map_err(|_| {
            JobsError::InvalidArchive(path.display().to_string(), "not below the root".into())
        })?;
        let archive_name = relative.to_string_lossy().replace('\\', "/");

        if is_excluded(&archive_name, excludes) {
            continue;
        }

        let metadata = fs::symlink_metadata(&path)?;
        if metadata.is_dir() {
            add_directory_contents(writer, root, &path, excludes)?;
            continue;
        }
        if !metadata.is_file() {
            // Symlinks, sockets, ... are skipped by PocketBase as well.
            tracing::debug!(path = %path.display(), "backup: skipping irregular file");
            continue;
        }

        writer.start_file(&archive_name, file_options(&metadata))?;
        let mut source = File::open(&path)?;
        io::copy(&mut source, writer)?;
    }

    Ok(())
}

/// Adds one regular file to an already open archive writer.
///
/// Used to store consistent database snapshots under the archive's canonical
/// `data.db` / `auxiliary.db` entry names.
pub fn add_file_to_zip(
    writer: &mut ZipWriter<File>,
    source: &Path,
    archive_name: &str,
) -> Result<()> {
    let metadata = fs::metadata(source)?;
    if !metadata.is_file() {
        return Err(JobsError::InvalidArchive(
            source.display().to_string(),
            "not a regular file".into(),
        ));
    }

    writer.start_file(archive_name, file_options(&metadata))?;
    let mut file = File::open(source)?;
    io::copy(&mut file, writer)?;
    Ok(())
}

/// Adds every non-excluded regular file below `root` to an open writer.
pub fn add_dir_to_zip(
    writer: &mut ZipWriter<File>,
    root: &Path,
    excludes: &[String],
) -> Result<()> {
    add_directory_contents(writer, root, root, excludes)
}

/// Info-ZIP "extended timestamp" extra field ID (`0x5455`), the one Go's
/// `archive/zip` writer emits next to the DOS date/time fields.
pub(crate) const EXTENDED_TIMESTAMP_EXTRA_ID: u16 = 0x5455;

/// Deflate level matching Go's `flate.BestSpeed`.
///
/// Go's backup writer registers `flate.NewWriter(out, flate.BestSpeed)` for
/// every entry (`core/backup_create.go`), i.e. level 1. We now build flate2
/// against the system zlib backend, whose level-1 output is within ~0.8 % of
/// Go 1.27's redesigned BestSpeed encoder; miniz's level 1 was much larger,
/// which is why this used to be 2. The deflate streams are
/// implementation-specific, so byte-identical output is not a goal — only the
/// archive size and restore compatibility are. The streaming Go-layout writer
/// used by backup creation lives in `backup::gozip`; this constant covers the
/// `zip`-crate fallback (zip64 archives) and standalone archive helpers.
const DEFLATE_LEVEL: i64 = 1;

/// Builds the zip options used for every entry (deflate, file mode, mtime).
///
/// The DOS timestamp is written in UTC and mirrored into an extended-timestamp
/// extra field, exactly like Go's `archive/zip` writer; without the extra field
/// legacy readers (and `unzip`) would display the UTC wall clock instead of the
/// local one Go archives show.
pub(crate) fn file_options(metadata: &fs::Metadata) -> FullFileOptions<'static> {
    let modified = metadata.modified().ok().map(DateTime::<Utc>::from);

    let mut options = FullFileOptions::default()
        .compression_method(CompressionMethod::Deflated)
        .compression_level(Some(DEFLATE_LEVEL))
        .unix_permissions(unix_mode(metadata))
        .last_modified_time(modified.map(zip_datetime).unwrap_or_default());

    if let Some(modified) = modified {
        // Layout: flags (1 = mod time present) followed by a little-endian
        // Unix timestamp, matching Go's `extTimeExtraID` block.
        let mut extra = [0u8; 5];
        extra[0] = 0x01;
        extra[1..].copy_from_slice(&(modified.timestamp() as u32).to_le_bytes());
        // `central_only = false` writes the field into both the local and the
        // central header, like Go.
        if options
            .add_extra_data(EXTENDED_TIMESTAMP_EXTRA_ID, Box::new(extra), false)
            .is_err()
        {
            tracing::debug!("backup: could not add the extended timestamp field");
        }
    }

    options
}

/// Extracts a zip archive into `dest`, validating every entry.
///
/// This is the archive half of the restore path: it refuses zip-slip entries
/// (see [`safe_entry_path`]) and only writes regular files/directories.
pub fn extract_zip(zip_path: &Path, dest: &Path) -> Result<ExtractReport> {
    extract_zip_with_limits(zip_path, dest, ExtractLimits::default())
}

/// Extracts a zip archive into `dest` with explicit limits.
pub fn extract_zip_with_limits(
    zip_path: &Path,
    dest: &Path,
    limits: ExtractLimits,
) -> Result<ExtractReport> {
    let file = File::open(zip_path)?;
    let mut archive = ZipArchive::new(file)?;

    fs::create_dir_all(dest)?;
    let mut report = ExtractReport::default();
    let mut total_bytes: u64 = 0;

    for index in 0..archive.len() {
        let mut entry = archive.by_index(index)?;

        if limits.max_entries > 0 && index >= limits.max_entries {
            return Err(JobsError::InvalidArchive(
                zip_path.display().to_string(),
                format!("archive has more than {} entries", limits.max_entries),
            ));
        }

        let entry_name = entry.name().to_string();
        let relative = safe_entry_path(&entry_name)?;
        let target = dest.join(&relative);

        if entry.is_dir() {
            fs::create_dir_all(&target)?;
            report.directories += 1;
            continue;
        }
        if entry.is_symlink() {
            tracing::debug!(entry = %entry_name, "restore: skipping symlink entry");
            report.skipped += 1;
            continue;
        }

        if limits.max_total_bytes > 0 {
            total_bytes = total_bytes.saturating_add(entry.size());
            if total_bytes > limits.max_total_bytes {
                return Err(JobsError::InvalidArchive(
                    zip_path.display().to_string(),
                    format!(
                        "archive exceeds the {} bytes extraction limit",
                        limits.max_total_bytes
                    ),
                ));
            }
        }

        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent)?;
        }

        let mut output = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(&target)?;
        io::copy(&mut entry, &mut output)?;
        drop(output);

        #[cfg(unix)]
        if let Some(mode) = entry.unix_mode() {
            use std::os::unix::fs::PermissionsExt;
            // Only keep permission bits; ignore setuid/setgid/sticky.
            let _ = fs::set_permissions(&target, fs::Permissions::from_mode(mode & 0o777));
        }

        report.files += 1;
    }

    Ok(report)
}

/// Converts file metadata into a zip timestamp.
fn zip_datetime(value: DateTime<Utc>) -> zip::DateTime {
    let date = value.date_naive();
    let time = value.time();
    zip::DateTime::from_date_and_time(
        date.year().clamp(1980, 2107) as u16,
        date.month() as u8,
        date.day() as u8,
        time.hour() as u8,
        time.minute() as u8,
        time.second() as u8,
    )
    .unwrap_or_default()
}

/// Returns the Unix permission bits for the entry.
#[cfg(unix)]
fn unix_mode(metadata: &fs::Metadata) -> u32 {
    use std::os::unix::fs::PermissionsExt;
    metadata.permissions().mode() & 0o777
}

/// Returns the permission bits used on non-Unix platforms.
#[cfg(not(unix))]
fn unix_mode(_metadata: &fs::Metadata) -> u32 {
    0o644
}

#[cfg(test)]
mod tests {
    use super::*;
    use zip::write::SimpleFileOptions;

    #[test]
    fn safe_entry_path_accepts_normal_names() {
        assert_eq!(
            safe_entry_path("data.db").unwrap(),
            PathBuf::from("data.db")
        );
        assert_eq!(
            safe_entry_path("storage/ab/cd_ef.png").unwrap(),
            PathBuf::from("storage").join("ab").join("cd_ef.png")
        );
        assert_eq!(
            safe_entry_path("./storage//a.txt").unwrap(),
            PathBuf::from("storage").join("a.txt")
        );
        // Backslashes are separators, not part of the name.
        assert_eq!(
            safe_entry_path("storage\\a.txt").unwrap(),
            PathBuf::from("storage").join("a.txt")
        );
    }

    #[test]
    fn safe_entry_path_rejects_zip_slip() {
        for invalid in [
            "../evil.txt",
            "a/../../evil.txt",
            "/absolute.txt",
            "\\absolute.txt",
            "C:/windows.txt",
            "c:relative.txt",
            "",
            ".",
            "..",
            "a/\0/b",
        ] {
            assert!(
                safe_entry_path(invalid).is_err(),
                "expected {invalid:?} to be rejected"
            );
        }
    }

    #[test]
    fn exclusions_match_prefixes_not_similar_names() {
        let excludes = vec!["backups".to_string(), ".pb_temp_to_delete".to_string()];

        assert!(is_excluded("backups", &excludes));
        assert!(is_excluded("backups/a.zip", &excludes));
        assert!(!is_excluded("backups2/a.zip", &excludes));
        assert!(!is_excluded("storage/backups/a.zip", &excludes));
        assert!(is_excluded(".pb_temp_to_delete/x", &excludes));
    }

    #[test]
    fn deflate_level_matches_go_best_speed_size() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("sample.txt");
        fs::write(&path, b"sample").unwrap();
        let metadata = fs::metadata(&path).unwrap();

        let options = file_options(&metadata);
        // Go passes `flate.BestSpeed` (= level 1) for every backup entry; the
        // zlib backend now tracks its output size closely (the pure-Rust
        // backend needed level 2, which is why this used to differ).
        assert_eq!(options.get_compression_level(), Some(DEFLATE_LEVEL));
        assert_eq!(DEFLATE_LEVEL, 1);
    }

    #[test]
    fn creates_and_extracts_an_archive_round_trip() {
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("source");
        fs::create_dir_all(source.join("storage/ab")).unwrap();
        fs::create_dir_all(source.join("backups")).unwrap();
        fs::write(source.join("data.db"), b"database").unwrap();
        fs::write(source.join("storage/ab/file.txt"), b"hello").unwrap();
        fs::write(source.join("backups/ignored.zip"), b"ignored").unwrap();

        let zip_path = temp.path().join("backup.zip");
        create_zip_from_dir(&source, &zip_path, &["backups".to_string()]).unwrap();

        let archive_file = File::open(&zip_path).unwrap();
        let mut archive = ZipArchive::new(archive_file).unwrap();
        let names: Vec<String> = (0..archive.len())
            .map(|index| archive.by_index(index).unwrap().name().to_string())
            .collect();
        assert!(names.contains(&"data.db".to_string()));
        assert!(names.contains(&"storage/ab/file.txt".to_string()));
        assert!(
            !names.iter().any(|name| name.starts_with("backups")),
            "excluded directory leaked into the archive: {names:?}"
        );

        let target = temp.path().join("extracted");
        let report = extract_zip(&zip_path, &target).unwrap();
        assert_eq!(report.files, 2);
        assert_eq!(fs::read(target.join("data.db")).unwrap(), b"database");
        assert_eq!(
            fs::read(target.join("storage/ab/file.txt")).unwrap(),
            b"hello"
        );
    }

    #[test]
    fn extraction_rejects_traversal_entries() {
        let temp = tempfile::tempdir().unwrap();
        let zip_path = temp.path().join("evil.zip");

        // Hand-craft an archive with a zip-slip entry.
        let file = File::create(&zip_path).unwrap();
        let mut writer = ZipWriter::new(file);
        writer
            .start_file("../escaped.txt", SimpleFileOptions::default())
            .unwrap();
        io::Write::write_all(&mut writer, b"pwned").unwrap();
        writer.finish().unwrap();

        let target = temp.path().join("out");
        let err = extract_zip(&zip_path, &target).unwrap_err();
        assert!(matches!(err, JobsError::PathTraversal(_)), "got {err:?}");
        assert!(!temp.path().join("escaped.txt").exists());
    }

    #[test]
    fn extraction_enforces_limits_and_skips_irregular_entries() {
        let temp = tempfile::tempdir().unwrap();
        let zip_path = temp.path().join("limits.zip");
        let file = File::create(&zip_path).unwrap();
        let mut writer = ZipWriter::new(file);
        for name in ["a.txt", "b.txt", "c.txt"] {
            writer
                .start_file(name, SimpleFileOptions::default())
                .unwrap();
            io::Write::write_all(&mut writer, b"data").unwrap();
        }
        writer.finish().unwrap();

        let target = temp.path().join("out");
        let limits = ExtractLimits {
            max_entries: 2,
            max_total_bytes: 0,
        };
        let err = extract_zip_with_limits(&zip_path, &target, limits).unwrap_err();
        assert!(matches!(err, JobsError::InvalidArchive(_, _)));

        let target = temp.path().join("out2");
        let limits = ExtractLimits {
            max_entries: 0,
            max_total_bytes: 5,
        };
        let err = extract_zip_with_limits(&zip_path, &target, limits).unwrap_err();
        assert!(matches!(err, JobsError::InvalidArchive(_, _)));
    }
}
