//! Minimal ZIP writer that mirrors Go's `archive/zip` byte layout.
//!
//! PocketBase creates backups with `archive/zip` and registers
//! `flate.NewWriter(out, flate.BestSpeed)` as the deflate compressor
//! (`core/backup_create.go`). The Rust `zip` crate streams with seekable
//! writers, so it patches the local header sizes and omits the data
//! descriptor: the archive is valid but its entry headers differ from Go's
//! (flag bit 3 is never set and every entry is 16 bytes shorter).
//!
//! This writer reproduces the layout Go produces for regular, non-zip64
//! archives:
//!
//! * local header with CRC/sizes zeroed and flag `0x0008` set;
//! * a raw deflate stream at level 1 (`BestSpeed`), produced by the
//!   byte-exact port of Go's `compress/flate` in `ferrobase_files::deflate`
//!   (a level 1 `RawDeflateWriter`);
//! * a 16-byte data descriptor (`PK\x07\x08` + CRC + sizes);
//! * DOS date/time in UTC plus the Info-ZIP extended-timestamp extra field
//!   (`0x5455`), matching `FileInfoHeader` + `CreateHeader`;
//! * creator `unix`, version 2.0 and the Unix mode in the external attributes.
//!
//! Combined with Go's compressor this makes the whole archive byte-identical to
//! PocketBase's for the same input files and timestamps. Very large archives
//! fall back to the `zip` crate (zip64) in [`super::BackupManager`]; this
//! writer rejects zip64 inputs instead of emitting a corrupt archive.

use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

use chrono::{DateTime, Datelike, Timelike, Utc};
use crc32fast::Hasher;
use ferrobase_files::deflate::{Level, RawDeflateWriter};

use super::archive::is_excluded;
use crate::error::{JobsError, Result};

const LOCAL_FILE_HEADER_SIGNATURE: u32 = 0x0403_4b50;
const DATA_DESCRIPTOR_SIGNATURE: u32 = 0x0807_4b50;
const CENTRAL_DIRECTORY_SIGNATURE: u32 = 0x0201_4b50;
const END_OF_CENTRAL_DIRECTORY_SIGNATURE: u32 = 0x0605_4b50;

/// Local/central header flag: sizes follow in a data descriptor.
const FLAG_DATA_DESCRIPTOR: u16 = 0x0008;
/// Local/central header flag: name/comment are UTF-8.
const FLAG_UTF8: u16 = 0x0800;

const VERSION_NEEDED: u16 = 20;
/// Creator `unix` (3) in the high byte, ZIP 2.0 in the low byte.
const VERSION_MADE_BY: u16 = (3 << 8) | 20;
/// Info-ZIP extended timestamp extra field id.
const EXTENDED_TIMESTAMP_ID: u16 = 0x5455;

/// One central-directory record retained until [`GoZipWriter::finish`].
struct CentralEntry {
    name: Vec<u8>,
    flags: u16,
    dos_time: u16,
    dos_date: u16,
    crc32: u32,
    compressed: u64,
    uncompressed: u64,
    extra: Vec<u8>,
    external_attrs: u32,
    offset: u64,
}

/// Writes a Go-compatible (non-zip64) ZIP archive to `out`.
pub(crate) struct GoZipWriter<W: Write> {
    out: W,
    offset: u64,
    entries: Vec<CentralEntry>,
}

impl<W: Write> GoZipWriter<W> {
    /// Creates a writer that will emit the archive into `out`.
    pub(crate) fn new(out: W) -> Self {
        Self {
            out,
            offset: 0,
            entries: Vec::new(),
        }
    }

    /// Adds one regular file, reading its metadata for the timestamp/mode.
    pub(crate) fn add_path(&mut self, archive_name: &str, path: &Path) -> Result<()> {
        let metadata = fs::metadata(path)?;
        if !metadata.is_file() {
            return Err(JobsError::InvalidArchive(
                path.display().to_string(),
                "not a regular file".into(),
            ));
        }
        let mut file = File::open(path)?;
        self.add_reader(archive_name, &metadata, &mut file)
    }

    /// Adds one entry whose bytes come from `reader`.
    pub(crate) fn add_reader(
        &mut self,
        archive_name: &str,
        metadata: &fs::Metadata,
        reader: &mut dyn Read,
    ) -> Result<()> {
        if self.entries.len() >= u16::MAX as usize {
            return Err(JobsError::InvalidArchive(
                archive_name.to_owned(),
                "too many entries for a non-zip64 archive".into(),
            ));
        }

        let name = archive_name.as_bytes().to_vec();
        let (utf8_valid, utf8_required) = detect_utf8(archive_name);
        let mut flags = FLAG_DATA_DESCRIPTOR;
        if utf8_required && utf8_valid {
            flags |= FLAG_UTF8;
        }

        let modified = metadata.modified().ok().map(DateTime::<Utc>::from);
        let (dos_time, dos_date) = modified.map(dos_timestamp).unwrap_or((0, (1 << 5) | 1)); // 1980-01-01 00:00:00
        let extra = modified.map(extended_timestamp).unwrap_or_default();
        let external_attrs = unix_mode(metadata) << 16;

        let offset = self.offset;
        self.write_local_header(
            &name,
            flags,
            dos_time,
            dos_date,
            u16::try_from(extra.len()).unwrap_or(u16::MAX),
            &extra,
        )?;

        let mut hasher = Hasher::new();
        let mut compressed: u64 = 0;
        let mut uncompressed: u64 = 0;
        {
            // Go's `flate.NewWriter(out, flate.BestSpeed)` (raw DEFLATE, level
            // 1). The port appends everything it produced since the previous
            // call, so the archive can stream without buffering a whole entry.
            let mut encoder = RawDeflateWriter::new(Level::BestSpeed);
            let mut buffer = [0u8; 32 * 1024];
            let mut encoded = Vec::with_capacity(64 * 1024);
            loop {
                let read = reader.read(&mut buffer)?;
                if read == 0 {
                    break;
                }
                hasher.update(&buffer[..read]);
                uncompressed += read as u64;
                encoded.clear();
                encoder.write(&buffer[..read], &mut encoded);
                compressed += encoded.len() as u64;
                self.write_all(&encoded)?;
            }
            encoded.clear();
            encoder.finish(&mut encoded);
            compressed += encoded.len() as u64;
            self.write_all(&encoded)?;
        }
        let crc32 = hasher.finalize();

        check_entry_fits_non_zip64(compressed, uncompressed, archive_name)?;
        self.write_all(&DATA_DESCRIPTOR_SIGNATURE.to_le_bytes())?;
        self.write_all(&crc32.to_le_bytes())?;
        self.write_all(&(compressed as u32).to_le_bytes())?;
        self.write_all(&(uncompressed as u32).to_le_bytes())?;

        self.entries.push(CentralEntry {
            name,
            flags,
            dos_time,
            dos_date,
            crc32,
            compressed,
            uncompressed,
            extra,
            external_attrs,
            offset,
        });
        Ok(())
    }

    /// Recursively adds every non-excluded regular file below `root`.
    ///
    /// Entries are visited in lexical order, exactly like Go's
    /// `fs.WalkDir` in `copyDirToZip`.
    pub(crate) fn add_dir(&mut self, root: &Path, excludes: &[String]) -> Result<()> {
        self.add_dir_inner(root, root, excludes)
    }

    fn add_dir_inner(&mut self, root: &Path, directory: &Path, excludes: &[String]) -> Result<()> {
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
                self.add_dir_inner(root, &path, excludes)?;
            } else if metadata.is_file() {
                self.add_path(&archive_name, &path)?;
            }
            // Symlinks, sockets, ... are skipped like PocketBase.
        }
        Ok(())
    }

    /// Writes the central directory and the end-of-central-directory record.
    pub(crate) fn finish(mut self) -> Result<W> {
        let central_offset = self.offset;
        let entries = std::mem::take(&mut self.entries);
        for entry in &entries {
            self.write_central_entry(entry)?;
        }
        let central_size = self.offset - central_offset;

        if entries.len() > u16::MAX as usize
            || central_size > u32::MAX as u64
            || central_offset > u32::MAX as u64
        {
            return Err(zip64_required("<central directory>"));
        }

        self.write_all(&END_OF_CENTRAL_DIRECTORY_SIGNATURE.to_le_bytes())?;
        self.write_all(&0u16.to_le_bytes())?; // disk number
        self.write_all(&0u16.to_le_bytes())?; // disk with central directory
        let count = entries.len() as u16;
        self.write_all(&count.to_le_bytes())?;
        self.write_all(&count.to_le_bytes())?;
        self.write_all(&(central_size as u32).to_le_bytes())?;
        self.write_all(&(central_offset as u32).to_le_bytes())?;
        self.write_all(&0u16.to_le_bytes())?; // comment length
        self.out.flush()?;
        Ok(self.out)
    }

    fn write_local_header(
        &mut self,
        name: &[u8],
        flags: u16,
        dos_time: u16,
        dos_date: u16,
        extra_len: u16,
        extra: &[u8],
    ) -> Result<()> {
        self.write_all(&LOCAL_FILE_HEADER_SIGNATURE.to_le_bytes())?;
        self.write_all(&VERSION_NEEDED.to_le_bytes())?;
        self.write_all(&flags.to_le_bytes())?;
        self.write_all(&8u16.to_le_bytes())?; // deflate
        self.write_all(&dos_time.to_le_bytes())?;
        self.write_all(&dos_date.to_le_bytes())?;
        self.write_all(&0u32.to_le_bytes())?; // crc32 (in descriptor)
        self.write_all(&0u32.to_le_bytes())?; // compressed size (in descriptor)
        self.write_all(&0u32.to_le_bytes())?; // uncompressed size (in descriptor)
        self.write_all(&(name.len() as u16).to_le_bytes())?;
        self.write_all(&extra_len.to_le_bytes())?;
        self.write_all(name)?;
        self.write_all(extra)?;
        Ok(())
    }

    fn write_central_entry(&mut self, entry: &CentralEntry) -> Result<()> {
        self.write_all(&CENTRAL_DIRECTORY_SIGNATURE.to_le_bytes())?;
        self.write_all(&VERSION_MADE_BY.to_le_bytes())?;
        self.write_all(&VERSION_NEEDED.to_le_bytes())?;
        self.write_all(&entry.flags.to_le_bytes())?;
        self.write_all(&8u16.to_le_bytes())?; // deflate
        self.write_all(&entry.dos_time.to_le_bytes())?;
        self.write_all(&entry.dos_date.to_le_bytes())?;
        self.write_all(&entry.crc32.to_le_bytes())?;
        self.write_all(&(entry.compressed as u32).to_le_bytes())?;
        self.write_all(&(entry.uncompressed as u32).to_le_bytes())?;
        self.write_all(&(entry.name.len() as u16).to_le_bytes())?;
        self.write_all(&(entry.extra.len() as u16).to_le_bytes())?;
        self.write_all(&0u16.to_le_bytes())?; // comment length
        self.write_all(&0u16.to_le_bytes())?; // disk number start
        self.write_all(&0u16.to_le_bytes())?; // internal attributes
        self.write_all(&entry.external_attrs.to_le_bytes())?;
        self.write_all(&(entry.offset as u32).to_le_bytes())?;
        self.write_all(&entry.name)?;
        self.write_all(&entry.extra)?;
        Ok(())
    }

    fn write_all(&mut self, bytes: &[u8]) -> Result<()> {
        self.out.write_all(bytes)?;
        self.offset += bytes.len() as u64;
        Ok(())
    }
}

/// Returns `true` when an archive rooted at `root` might exceed the non-zip64
/// limits (the caller then falls back to the `zip` crate).
pub(crate) fn archive_requires_zip64(root: &Path, excludes: &[String]) -> Result<bool> {
    let mut total: u64 = 0;
    // Leave room for per-entry headers and descriptors.
    const LIMIT: u64 = u32::MAX as u64 - (64 * 1024 * 1024);
    fn walk(dir: &Path, root: &Path, excludes: &[String], total: &mut u64) -> Result<bool> {
        for entry in fs::read_dir(dir)? {
            let path = entry?.path();
            let relative = path.strip_prefix(root).map_err(|_| {
                JobsError::InvalidArchive(path.display().to_string(), "not below the root".into())
            })?;
            let archive_name = relative.to_string_lossy().replace('\\', "/");
            if is_excluded(&archive_name, excludes) {
                continue;
            }
            let metadata = fs::symlink_metadata(&path)?;
            if metadata.is_dir() {
                if walk(&path, root, excludes, total)? {
                    return Ok(true);
                }
            } else if metadata.is_file() {
                if metadata.len() > LIMIT {
                    return Ok(true);
                }
                *total = total.saturating_add(metadata.len());
                if *total > LIMIT {
                    return Ok(true);
                }
            }
        }
        Ok(false)
    }
    walk(root, root, excludes, &mut total)
}

/// Go's `detectUTF8` (`archive/zip/writer.go`): `(valid, required)`.
///
/// Rust strings are always valid UTF-8, so only the "requires UTF-8" half can
/// vary; names outside printable ASCII (or containing a backslash) need the
/// UTF-8 flag.
fn detect_utf8(value: &str) -> (bool, bool) {
    let mut required = false;
    for character in value.chars() {
        let code = character as u32;
        // Forbid 0x7e and 0x5c since EUC-KR and Shift-JIS replace those.
        if !(0x20..=0x7d).contains(&code) || code == 0x5c {
            required = true;
        }
    }
    (true, required)
}

/// Converts a UTC timestamp to Go's MS-DOS `(time, date)` pair.
fn dos_timestamp(modified: DateTime<Utc>) -> (u16, u16) {
    let year = modified.year().clamp(1980, 2107) as u16;
    let date = ((year - 1980) << 9) | ((modified.month() as u16) << 5) | (modified.day() as u16);
    let time = ((modified.hour() as u16) << 11)
        | ((modified.minute() as u16) << 5)
        | ((modified.second() as u16) / 2);
    (time, date)
}

/// Info-ZIP extended timestamp extra field (`0x5455`): flags + Unix mtime.
fn extended_timestamp(modified: DateTime<Utc>) -> Vec<u8> {
    let unix = modified.timestamp() as u32;
    let mut extra = Vec::with_capacity(9);
    extra.extend_from_slice(&EXTENDED_TIMESTAMP_ID.to_le_bytes());
    extra.extend_from_slice(&5u16.to_le_bytes());
    extra.push(1); // mod time present
    extra.extend_from_slice(&unix.to_le_bytes());
    extra
}

/// Unix mode used in `ExternalAttrs` (`fileModeToUnixMode` in Go).
fn unix_mode(metadata: &fs::Metadata) -> u32 {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        metadata.permissions().mode()
    }
    #[cfg(not(unix))]
    {
        let _ = metadata;
        0o100644
    }
}

/// Rejects entries whose 32-bit size fields would overflow.
///
/// Go's `archive/zip` switches to zip64 for such entries; this writer does not
/// implement zip64, so [`super::BackupManager`] must pick the `zip`-crate
/// fallback before reaching this point (see [`archive_requires_zip64`]).
fn check_entry_fits_non_zip64(compressed: u64, uncompressed: u64, name: &str) -> Result<()> {
    if compressed > u32::MAX as u64 || uncompressed > u32::MAX as u64 {
        return Err(zip64_required(name));
    }
    Ok(())
}

fn zip64_required(name: &str) -> JobsError {
    JobsError::InvalidArchive(
        name.to_owned(),
        "archive exceeds the non-zip64 limits".into(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn options() -> (fs::Metadata, Vec<u8>) {
        let dir = std::env::temp_dir().join(format!(
            "ferrobase-gozip-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("a.txt");
        fs::write(&path, b"hello hello hello").unwrap();
        let metadata = fs::metadata(&path).unwrap();
        let _ = fs::remove_dir_all(&dir);
        (metadata, b"hello hello hello".to_vec())
    }

    #[test]
    fn writes_go_style_headers_and_descriptors() {
        let (metadata, data) = options();
        let mut writer = GoZipWriter::new(Cursor::new(Vec::new()));
        writer
            .add_reader("a.txt", &metadata, &mut Cursor::new(data.clone()))
            .unwrap();
        let bytes = writer.finish().unwrap().into_inner();

        // Local header: flag bit 3 set, sizes zero, deflate method.
        assert_eq!(&bytes[0..4], &LOCAL_FILE_HEADER_SIGNATURE.to_le_bytes());
        let flags = u16::from_le_bytes([bytes[6], bytes[7]]);
        assert_eq!(flags & FLAG_DATA_DESCRIPTOR, FLAG_DATA_DESCRIPTOR);
        assert_eq!(u16::from_le_bytes([bytes[8], bytes[9]]), 8);
        assert_eq!(&bytes[14..26], &[0u8; 12]);

        // Data descriptor follows the deflate stream and repeats the sizes.
        assert!(
            bytes
                .windows(4)
                .any(|window| { window == DATA_DESCRIPTOR_SIGNATURE.to_le_bytes().as_slice() })
        );

        // The archive is readable by the `zip` crate and round-trips.
        let mut archive = zip::ZipArchive::new(Cursor::new(bytes)).unwrap();
        let mut file = archive.by_name("a.txt").unwrap();
        let mut restored = Vec::new();
        file.read_to_end(&mut restored).unwrap();
        assert_eq!(restored, data);
    }

    #[test]
    fn utf8_flag_is_set_only_when_required() {
        assert_eq!(detect_utf8("ascii.tmp"), (true, false));
        assert_eq!(detect_utf8("héllo.txt"), (true, true));
    }

    #[test]
    fn directory_entries_are_sorted_and_excluded() {
        let dir = std::env::temp_dir().join(format!(
            "ferrobase-gozip-dir-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(dir.join("storage/b")).unwrap();
        fs::create_dir_all(dir.join("backups")).unwrap();
        fs::write(dir.join("types.d.ts"), b"types").unwrap();
        fs::write(dir.join("storage/b/2.bin"), b"two").unwrap();
        fs::write(dir.join("storage/b/1.bin"), b"one").unwrap();
        fs::write(dir.join("backups/skip.zip"), b"skip").unwrap();

        let mut writer = GoZipWriter::new(Cursor::new(Vec::new()));
        writer.add_dir(&dir, &["backups".to_owned()]).unwrap();
        let bytes = writer.finish().unwrap().into_inner();
        let archive = zip::ZipArchive::new(Cursor::new(bytes)).unwrap();
        let names: Vec<String> = archive.file_names().map(str::to_owned).collect();
        assert_eq!(
            names,
            vec![
                "storage/b/1.bin".to_owned(),
                "storage/b/2.bin".to_owned(),
                "types.d.ts".to_owned()
            ]
        );

        let _ = fs::remove_dir_all(&dir);
    }

    // -----------------------------------------------------------------------
    // Whole-archive parity against Go's `archive/zip`
    // -----------------------------------------------------------------------

    /// Deterministic fixture tree used by the committed Go golden archive.
    ///
    /// `tests/fixtures/gozip/golden.zip` was produced by a Go 1.27 program that
    /// created exactly these files (same names, contents, `1700000000` mtime and
    /// `0644` mode) and zipped them with `archive/zip` plus
    /// `flate.NewWriter(out, flate.BestSpeed)`, mirroring PocketBase's
    /// `copyDirToZip`. Regenerate it with that program, never by hand.
    fn write_golden_fixture(root: &Path) {
        const MTIME: u64 = 1_700_000_000;

        // Go: rng = rng*1664525 + 1013904223; byte = byte(rng >> 24)
        let mut rng: u32 = 0x1234_5678;
        let mut random = Vec::with_capacity(70_000);
        while random.len() < 70_000 {
            rng = rng.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            random.push((rng >> 24) as u8);
        }
        // GO: pages of literals separated by binary headers.
        let mixed: Vec<u8> = (0..140_000)
            .map(|i| {
                if i % 4096 < 64 {
                    i as u8
                } else {
                    b'A' + (i % 13) as u8
                }
            })
            .collect();

        let files: [(&str, Vec<u8>); 6] = [
            (
                "settings.json",
                br#"{"meta":{"appName":"ferrobase-golden"},"backups":{"cronMaxKeep":3}}"#.to_vec(),
            ),
            (
                "types.d.ts",
                "declare namespace $ {\n  interface Record { id: string }\n}\n"
                    .repeat(900)
                    .into_bytes(),
            ),
            ("storage/ab/cd/.attrs", Vec::new()),
            (
                "storage/ab/cd/note_0123456789.txt",
                "hello storage ".repeat(500).into_bytes(),
            ),
            ("storage/data.db", random),
            ("auxiliary.db", mixed),
        ];

        for (name, data) in files {
            let path = root.join(name);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, data).unwrap();
            let file = fs::OpenOptions::new().write(true).open(&path).unwrap();
            file.set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(MTIME))
                .unwrap();
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn archive_is_byte_identical_to_go() {
        let dir = tempfile::tempdir().unwrap();
        write_golden_fixture(dir.path());

        let mut writer = GoZipWriter::new(Vec::new());
        writer.add_dir(dir.path(), &[]).unwrap();
        let bytes = writer.finish().unwrap();

        let golden = fs::read(format!(
            "{}/tests/fixtures/gozip/golden.zip",
            env!("CARGO_MANIFEST_DIR")
        ))
        .unwrap();
        assert_eq!(
            bytes.len(),
            golden.len(),
            "archive length (first difference at {:?})",
            bytes.iter().zip(&golden).position(|(a, b)| a != b)
        );
        assert_eq!(bytes, golden, "archive bytes");
    }

    // -----------------------------------------------------------------------
    // zip64 fallback
    // -----------------------------------------------------------------------

    #[test]
    fn oversized_inputs_select_the_zip64_fallback() {
        // The writer refuses inputs that cannot be represented with 32-bit
        // offsets/sizes, and `BackupManager::build_archive` then uses the
        // `zip`-crate path. The decision only stats files, so sparse files are
        // enough to exercise the >4 GiB branch without writing 4 GiB.
        const LIMIT: u64 = u32::MAX as u64 - (64 * 1024 * 1024);

        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("small.txt"), b"small").unwrap();
        assert!(!archive_requires_zip64(dir.path(), &[]).unwrap());

        let big = dir.path().join("big.bin");
        let file = File::create(&big).unwrap();
        file.set_len(LIMIT + 1).unwrap();
        drop(file);
        assert!(archive_requires_zip64(dir.path(), &[]).unwrap());

        // Excluded entries (e.g. the backups directory) do not count.
        assert!(!archive_requires_zip64(dir.path(), &["big.bin".to_owned()]).unwrap());

        // The writer's own guards reject anything the estimate missed.
        assert!(check_entry_fits_non_zip64(u32::MAX as u64, 1, "ok.bin").is_ok());
        assert!(check_entry_fits_non_zip64(1, u32::MAX as u64, "ok.bin").is_ok());
        assert!(check_entry_fits_non_zip64(u32::MAX as u64 + 1, 1, "big.bin").is_err());
        assert!(check_entry_fits_non_zip64(1, u32::MAX as u64 + 1, "big.bin").is_err());
    }

    #[test]
    fn too_many_entries_are_rejected_instead_of_truncating() {
        let mut writer = GoZipWriter::new(Cursor::new(Vec::new()));
        // The guard fires before any compression, so pre-fill the record list
        // rather than compressing 65535 entries.
        for _ in 0..u16::MAX as usize {
            writer.entries.push(CentralEntry {
                name: Vec::new(),
                flags: 0,
                dos_time: 0,
                dos_date: 0,
                crc32: 0,
                compressed: 0,
                uncompressed: 0,
                extra: Vec::new(),
                external_attrs: 0,
                offset: 0,
            });
        }
        let (metadata, data) = options();
        let error = writer
            .add_reader("a.txt", &metadata, &mut Cursor::new(data))
            .unwrap_err();
        assert!(
            matches!(error, JobsError::InvalidArchive(_, _)),
            "unexpected error: {error:?}"
        );
    }
}
