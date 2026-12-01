//! Minimal ZIP writer that mirrors Go's `archive/zip` byte layout.
//!
//! PocketBase creates backups with `archive/zip` and registers
//! `flate.NewWriter(out, flate.BestSpeed)` as the deflate compressor
//! (`core/backup_create.go`). The Rust `zip` crate streams with seekable
//! writers, so it patches the local header sizes and omits the data
//! descriptor: the archive is valid but its entry headers differ from Go's
//! (flag bit 3 is never set and every entry is 16 bytes shorter).
//!
//! This writer reproduces the layout Go produces, including its zip64
//! fallback:
//!
//! * local header with CRC/sizes zeroed and flag `0x0008` set;
//! * a raw deflate stream at level 1 (`BestSpeed`), produced by the
//!   byte-exact port of Go's `compress/flate` in `ferrobase_files::deflate`
//!   (a level 1 `RawDeflateWriter`);
//! * a data descriptor (`PK\x07\x08` + CRC + sizes) — 16 bytes, or 24 bytes
//!   with 64-bit sizes once an entry is `>= 0xFFFFFFFF` bytes, exactly like
//!   `archive/zip` (`uint32max` is inclusive in `FileHeader.isZip64`);
//! * DOS date/time in UTC plus the Info-ZIP extended-timestamp extra field
//!   (`0x5455`), matching `FileInfoHeader` + `CreateHeader`;
//! * creator `unix`, version 2.0 and the Unix mode in the external attributes;
//! * the zip64 central-directory extra (`0x0001`) for entries whose sizes or
//!   offset reach `0xFFFFFFFF`; Go 1.27 writes only the fields that overflow,
//!   in the order uncompressed, compressed, offset;
//! * the zip64 end-of-central-directory record + locator whenever an entry
//!   needed a zip64 extra, or the entry count / directory size / offset do.
//!
//! Combined with Go's compressor this makes the whole archive byte-identical to
//! PocketBase's for the same input files and timestamps, for both regular and
//! zip64 archives. The boundary comparisons are reproduced exactly as Go 1.27
//! implements them: the central extra is added at `>= 0xFFFFFFFF` but the
//! 64-bit data descriptor only above it, and the regular end record keeps its
//! real values whenever the zip64 records were triggered by an entry alone.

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
const ZIP64_END_OF_CENTRAL_DIRECTORY_SIGNATURE: u32 = 0x0606_4b50;
const ZIP64_END_OF_CENTRAL_DIRECTORY_LOCATOR_SIGNATURE: u32 = 0x0706_4b50;

/// Local/central header flag: sizes follow in a data descriptor.
const FLAG_DATA_DESCRIPTOR: u16 = 0x0008;
/// Local/central header flag: name/comment are UTF-8.
const FLAG_UTF8: u16 = 0x0800;

const VERSION_NEEDED: u16 = 20;
/// `archive/zip`'s `zipVersion45`: required when a file uses zip64 sizes.
const VERSION_NEEDED_ZIP64: u16 = 45;
/// Creator `unix` (3) in the high byte, ZIP 2.0 in the low byte.
const VERSION_MADE_BY: u16 = (3 << 8) | 20;
/// Zip64 end-of-central-directory "version made by/needed".
const VERSION_MADE_BY_ZIP64: u16 = 45;
/// Info-ZIP extended timestamp extra field id.
const EXTENDED_TIMESTAMP_ID: u16 = 0x5455;
/// Zip64 extended information extra field id.
const ZIP64_EXTRA_ID: u16 = 0x0001;

/// `archive/zip`'s `uint32max`: the 32-bit sentinel *and* zip64 threshold.
const UINT32_MAX: u64 = u32::MAX as u64;
/// `archive/zip`'s `uint16max`: the entry-count zip64 threshold.
const UINT16_MAX: u64 = u16::MAX as u64;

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
    /// Whether any central record needed a zip64 extra field.
    ///
    /// Go 1.27 emits the zip64 end record whenever this is true, even when the
    /// end record's own count/size/offset still fit in 32 bits.
    used_zip64: bool,
}

impl<W: Write> GoZipWriter<W> {
    /// Creates a writer that will emit the archive into `out`.
    pub(crate) fn new(out: W) -> Self {
        Self {
            out,
            offset: 0,
            entries: Vec::new(),
            used_zip64: false,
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

        self.write_data_descriptor(crc32, compressed, uncompressed)?;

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

    /// Writes the trailing data descriptor Go's streaming writer emits.
    ///
    /// Go 1.27 switches to 8-byte sizes only when a size is **strictly
    /// greater** than `uint32max` (`fileWriter.writeDataDescriptor`), so an
    /// entry of exactly `0xFFFFFFFF` bytes still gets a 16-byte descriptor.
    /// The local header keeps its 32-bit zeroed sizes in both cases.
    fn write_data_descriptor(
        &mut self,
        crc32: u32,
        compressed: u64,
        uncompressed: u64,
    ) -> Result<()> {
        self.write_all(&DATA_DESCRIPTOR_SIGNATURE.to_le_bytes())?;
        self.write_all(&crc32.to_le_bytes())?;
        if descriptor_is_zip64(compressed, uncompressed) {
            self.write_all(&compressed.to_le_bytes())?;
            self.write_all(&uncompressed.to_le_bytes())?;
        } else {
            self.write_all(&(compressed as u32).to_le_bytes())?;
            self.write_all(&(uncompressed as u32).to_le_bytes())?;
        }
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
    ///
    /// Mirrors `archive/zip.Writer.Close` (Go 1.27): whenever an entry needed
    /// a zip64 extra, or the record count / directory size / directory offset
    /// reaches the 16/32-bit limit, the zip64 end record and locator are
    /// written *before* the regular end record. The regular end record keeps
    /// the real values, clamped to the 16/32-bit fields.
    pub(crate) fn finish(mut self) -> Result<W> {
        let central_offset = self.offset;
        let entries = std::mem::take(&mut self.entries);
        for entry in &entries {
            self.write_central_entry(entry)?;
        }
        let central_size = self.offset - central_offset;

        let records = entries.len() as u64;
        let zip64 = self.used_zip64
            || records >= UINT16_MAX
            || central_size >= UINT32_MAX
            || central_offset >= UINT32_MAX;

        if zip64 {
            // Offset of the zip64 end record is the current end of the archive.
            let zip64_end_offset = self.offset;
            self.write_all(&ZIP64_END_OF_CENTRAL_DIRECTORY_SIGNATURE.to_le_bytes())?;
            self.write_all(&44u64.to_le_bytes())?; // record size minus signature+size
            self.write_all(&VERSION_MADE_BY_ZIP64.to_le_bytes())?;
            self.write_all(&VERSION_MADE_BY_ZIP64.to_le_bytes())?;
            self.write_all(&0u32.to_le_bytes())?; // this disk
            self.write_all(&0u32.to_le_bytes())?; // disk with central directory
            self.write_all(&records.to_le_bytes())?;
            self.write_all(&records.to_le_bytes())?;
            self.write_all(&central_size.to_le_bytes())?;
            self.write_all(&central_offset.to_le_bytes())?;

            self.write_all(&ZIP64_END_OF_CENTRAL_DIRECTORY_LOCATOR_SIGNATURE.to_le_bytes())?;
            self.write_all(&0u32.to_le_bytes())?; // disk with the zip64 end record
            self.write_all(&zip64_end_offset.to_le_bytes())?;
            self.write_all(&1u32.to_le_bytes())?; // total disks
        }

        self.write_all(&END_OF_CENTRAL_DIRECTORY_SIGNATURE.to_le_bytes())?;
        self.write_all(&0u16.to_le_bytes())?; // disk number
        self.write_all(&0u16.to_le_bytes())?; // disk with central directory
        // Go 1.27 does not force the sentinels here: when the zip64 records
        // were only needed because an entry overflowed, the regular end record
        // still carries the real (32-bit) values.
        let count = records.min(UINT16_MAX) as u16;
        self.write_all(&count.to_le_bytes())?;
        self.write_all(&count.to_le_bytes())?;
        self.write_all(&(central_size.min(UINT32_MAX) as u32).to_le_bytes())?;
        self.write_all(&(central_offset.min(UINT32_MAX) as u32).to_le_bytes())?;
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
        // Go 1.27 (`archive/zip.Writer.Close`): a zip64 extra is added when a
        // size or the offset reaches `uint32max`; the extra contains *only*
        // the fields that overflow, and the 32-bit fields carry
        // `min(value, uint32max)` rather than unconditional sentinels.
        let uncompressed_zip64 = entry.uncompressed >= UINT32_MAX;
        let compressed_zip64 = entry.compressed >= UINT32_MAX;
        let offset_zip64 = entry.offset >= UINT32_MAX;
        let needs_zip64 = uncompressed_zip64 || compressed_zip64 || offset_zip64;
        let zip64_extra = if needs_zip64 {
            Some(zip64_extra(
                uncompressed_zip64.then_some(entry.uncompressed),
                compressed_zip64.then_some(entry.compressed),
                offset_zip64.then_some(entry.offset),
            ))
        } else {
            None
        };
        self.used_zip64 |= needs_zip64;
        let extra_len = entry.extra.len() + zip64_extra.as_ref().map_or(0, |extra| extra.len());
        let version_needed = if needs_zip64 {
            VERSION_NEEDED_ZIP64
        } else {
            VERSION_NEEDED
        };

        self.write_all(&CENTRAL_DIRECTORY_SIGNATURE.to_le_bytes())?;
        self.write_all(&VERSION_MADE_BY.to_le_bytes())?;
        self.write_all(&version_needed.to_le_bytes())?;
        self.write_all(&entry.flags.to_le_bytes())?;
        self.write_all(&8u16.to_le_bytes())?; // deflate
        self.write_all(&entry.dos_time.to_le_bytes())?;
        self.write_all(&entry.dos_date.to_le_bytes())?;
        self.write_all(&entry.crc32.to_le_bytes())?;
        self.write_all(&(entry.compressed.min(UINT32_MAX) as u32).to_le_bytes())?;
        self.write_all(&(entry.uncompressed.min(UINT32_MAX) as u32).to_le_bytes())?;
        self.write_all(&(entry.name.len() as u16).to_le_bytes())?;
        self.write_all(&(extra_len as u16).to_le_bytes())?;
        self.write_all(&0u16.to_le_bytes())?; // comment length
        self.write_all(&0u16.to_le_bytes())?; // disk number start
        self.write_all(&0u16.to_le_bytes())?; // internal attributes
        self.write_all(&entry.external_attrs.to_le_bytes())?;
        self.write_all(&(entry.offset.min(UINT32_MAX) as u32).to_le_bytes())?;
        self.write_all(&entry.name)?;
        self.write_all(&entry.extra)?;
        if let Some(zip64_extra) = zip64_extra {
            self.write_all(&zip64_extra)?;
        }
        Ok(())
    }

    fn write_all(&mut self, bytes: &[u8]) -> Result<()> {
        self.out.write_all(bytes)?;
        self.offset += bytes.len() as u64;
        Ok(())
    }
}

/// `true` when the data descriptor must use 64-bit sizes.
///
/// Go 1.27 compares strictly (`FileHeader.CompressedSize64 > uint32max`), so a
/// 4 GiB−1 byte entry still gets the 16-byte descriptor.
fn descriptor_is_zip64(compressed: u64, uncompressed: u64) -> bool {
    compressed > UINT32_MAX || uncompressed > UINT32_MAX
}

/// The zip64 extended-information extra field Go appends to the central
/// record: id, then a size, then **only the fields that overflow** in the
/// fixed order uncompressed, compressed, offset (`archive/zip.Writer.Close`).
fn zip64_extra(uncompressed: Option<u64>, compressed: Option<u64>, offset: Option<u64>) -> Vec<u8> {
    let mut extra = Vec::with_capacity(28);
    extra.extend_from_slice(&ZIP64_EXTRA_ID.to_le_bytes());
    extra.extend_from_slice(&0u16.to_le_bytes()); // patched below
    for value in [uncompressed, compressed, offset].into_iter().flatten() {
        extra.extend_from_slice(&value.to_le_bytes());
    }
    let size = (extra.len() - 4) as u16;
    extra[2..4].copy_from_slice(&size.to_le_bytes());
    extra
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
    // zip64 layout against Go's `archive/zip`
    // -----------------------------------------------------------------------

    /// A central record with synthetic sizes/offset, used to exercise the zip64
    /// branches without writing 4 GiB of data.
    fn synthetic_entry(
        name: &str,
        compressed: u64,
        uncompressed: u64,
        offset: u64,
    ) -> CentralEntry {
        CentralEntry {
            name: name.as_bytes().to_vec(),
            flags: FLAG_DATA_DESCRIPTOR,
            dos_time: 0,
            dos_date: 0,
            crc32: 0,
            compressed,
            uncompressed,
            extra: Vec::new(),
            external_attrs: 0,
            offset,
        }
    }

    fn central_entry_bytes(entry: CentralEntry) -> Vec<u8> {
        let mut writer = GoZipWriter::new(Vec::new());
        writer.entries.push(entry);
        let bytes = writer.finish().unwrap();
        let name_len = u16::from_le_bytes(bytes[28..30].try_into().unwrap()) as usize;
        let extra_len = u16::from_le_bytes(bytes[30..32].try_into().unwrap()) as usize;
        bytes[..46 + name_len + extra_len].to_vec()
    }

    #[test]
    fn zip64_thresholds_match_go_uint32max() {
        // Go 1.27: the 64-bit *descriptor* is used only for sizes strictly
        // greater than `uint32max`, while the central zip64 extra is added at
        // `>= uint32max`.
        assert!(!descriptor_is_zip64(0, 0));
        assert!(!descriptor_is_zip64(UINT32_MAX, UINT32_MAX));
        assert!(descriptor_is_zip64(UINT32_MAX + 1, 0));
        assert!(descriptor_is_zip64(0, UINT32_MAX + 1));
    }

    #[test]
    fn zip64_data_descriptor_writes_64_bit_sizes_only_when_needed() {
        // Go's `writeDataDescriptor`: 16 bytes normally, 24 with zip64.
        let mut writer = GoZipWriter::new(Vec::new());
        writer.write_data_descriptor(0xAABB_CCDD, 3, 4).unwrap();
        assert_eq!(
            writer.out,
            vec![
                0x50, 0x4b, 0x07, 0x08, // PK\x07\x08
                0xDD, 0xCC, 0xBB, 0xAA, // crc32
                3, 0, 0, 0, // compressed, 32-bit
                4, 0, 0, 0, // uncompressed, 32-bit
            ]
        );

        // Exactly `uint32max` still uses the 32-bit descriptor.
        let mut writer = GoZipWriter::new(Vec::new());
        writer
            .write_data_descriptor(1, UINT32_MAX, UINT32_MAX)
            .unwrap();
        assert_eq!(writer.out.len(), 16);

        let mut writer = GoZipWriter::new(Vec::new());
        writer
            .write_data_descriptor(1, UINT32_MAX + 1, UINT32_MAX + 5)
            .unwrap();
        let mut expected = vec![0x50, 0x4b, 0x07, 0x08, 1, 0, 0, 0];
        expected.extend_from_slice(&(UINT32_MAX + 1).to_le_bytes());
        expected.extend_from_slice(&(UINT32_MAX + 5).to_le_bytes());
        assert_eq!(writer.out, expected);
        assert_eq!(writer.out.len(), 24);
    }

    #[test]
    fn zip64_extra_field_matches_go_field_order() {
        // Go 1.27 writes only the overflowing fields, in the fixed order
        // uncompressed, compressed, offset.
        let all = zip64_extra(Some(0x11), Some(0x22), Some(0x33));
        assert_eq!(all.len(), 4 + 24);
        assert_eq!(&all[0..2], &[0x01, 0x00]);
        assert_eq!(u16::from_le_bytes(all[2..4].try_into().unwrap()), 24);
        assert_eq!(u64::from_le_bytes(all[4..12].try_into().unwrap()), 0x11);
        assert_eq!(u64::from_le_bytes(all[12..20].try_into().unwrap()), 0x22);
        assert_eq!(u64::from_le_bytes(all[20..28].try_into().unwrap()), 0x33);

        let offset_only = zip64_extra(None, None, Some(0x33));
        assert_eq!(offset_only.len(), 4 + 8);
        assert_eq!(u16::from_le_bytes(offset_only[2..4].try_into().unwrap()), 8);
        assert_eq!(
            u64::from_le_bytes(offset_only[4..12].try_into().unwrap()),
            0x33
        );
    }

    #[test]
    fn central_entry_with_zip64_sizes_matches_go_headers() {
        // Only the overflowing field is a sentinel; the other keeps its value.
        let entry = synthetic_entry("a", 13, UINT32_MAX, 0);
        let flags = entry.flags;
        let bytes = central_entry_bytes(entry);

        assert_eq!(&bytes[0..4], &CENTRAL_DIRECTORY_SIGNATURE.to_le_bytes());
        assert_eq!(
            u16::from_le_bytes(bytes[4..6].try_into().unwrap()),
            VERSION_MADE_BY
        );
        assert_eq!(u16::from_le_bytes(bytes[6..8].try_into().unwrap()), 45);
        assert_eq!(bytes[8..10], flags.to_le_bytes());
        assert_eq!(u16::from_le_bytes(bytes[10..12].try_into().unwrap()), 8);
        assert_eq!(u32::from_le_bytes(bytes[20..24].try_into().unwrap()), 13);
        assert_eq!(
            u32::from_le_bytes(bytes[24..28].try_into().unwrap()),
            u32::MAX
        );
        assert_eq!(u16::from_le_bytes(bytes[28..30].try_into().unwrap()), 1);
        assert_eq!(u16::from_le_bytes(bytes[30..32].try_into().unwrap()), 12);
        assert_eq!(u32::from_le_bytes(bytes[42..46].try_into().unwrap()), 0);
        assert_eq!(&bytes[46..47], b"a");
        assert_eq!(
            bytes[47..59].as_ref(),
            zip64_extra(Some(UINT32_MAX), None, None).as_slice()
        );

        // Two overflowing fields: an id/size header plus compressed and offset
        // (20 bytes total), in Go's field order.
        let entry = synthetic_entry("b", UINT32_MAX + 1, 5, UINT32_MAX + 2);
        let bytes = central_entry_bytes(entry);
        assert_eq!(u16::from_le_bytes(bytes[6..8].try_into().unwrap()), 45);
        assert_eq!(
            u32::from_le_bytes(bytes[20..24].try_into().unwrap()),
            u32::MAX
        );
        assert_eq!(u32::from_le_bytes(bytes[24..28].try_into().unwrap()), 5);
        assert_eq!(u16::from_le_bytes(bytes[30..32].try_into().unwrap()), 20);
        assert_eq!(
            u32::from_le_bytes(bytes[42..46].try_into().unwrap()),
            u32::MAX
        );
        assert_eq!(
            bytes[47..67].as_ref(),
            zip64_extra(None, Some(UINT32_MAX + 1), Some(UINT32_MAX + 2)).as_slice()
        );
    }

    #[test]
    fn zip64_offset_overflow_keeps_go_version_and_field_values() {
        for offset in [UINT32_MAX, UINT32_MAX + 1] {
            let entry = synthetic_entry("a", 4, 5, offset);
            let bytes = central_entry_bytes(entry);

            // Any zip64 extra also bumps "version needed" to 4.5 in Go 1.27.
            assert_eq!(
                u16::from_le_bytes(bytes[6..8].try_into().unwrap()),
                VERSION_NEEDED_ZIP64,
                "offset {offset}"
            );
            // Sizes that fit keep their 32-bit values.
            assert_eq!(
                u32::from_le_bytes(bytes[20..24].try_into().unwrap()),
                4,
                "offset {offset}"
            );
            assert_eq!(
                u32::from_le_bytes(bytes[24..28].try_into().unwrap()),
                5,
                "offset {offset}"
            );
            assert_eq!(u16::from_le_bytes(bytes[30..32].try_into().unwrap()), 12);
            assert_eq!(
                u32::from_le_bytes(bytes[42..46].try_into().unwrap()),
                u32::MAX,
                "offset {offset}"
            );
            assert_eq!(
                bytes[47..59].as_ref(),
                zip64_extra(None, None, Some(offset)).as_slice(),
                "offset {offset}"
            );
            assert_eq!(bytes.len(), 46 + 1 + 12);
        }
    }

    fn footer(bytes: &[u8]) -> &[u8] {
        if bytes.len() >= 98
            && bytes[bytes.len() - 98..bytes.len() - 94]
                == ZIP64_END_OF_CENTRAL_DIRECTORY_SIGNATURE.to_le_bytes()
        {
            &bytes[bytes.len() - 98..]
        } else {
            &bytes[bytes.len() - 22..]
        }
    }

    #[test]
    fn zip64_end_record_triggers_at_go_entry_limit() {
        // Go 1.27: `usedZip64 || records >= uint16max || size >= uint32max ||
        // offset >= uint32max`. An empty central record is 46 bytes.
        for (count, zip64) in [(u16::MAX as usize - 1, false), (u16::MAX as usize, true)] {
            let mut writer = GoZipWriter::new(Vec::new());
            for _ in 0..count {
                writer.entries.push(synthetic_entry("", 0, 0, 0));
            }
            let bytes = writer.finish().unwrap();

            let central_size = count as u64 * 46;
            let footer = footer(&bytes);
            if !zip64 {
                assert_eq!(footer.len(), 22);
                assert_eq!(
                    &footer[0..4],
                    &END_OF_CENTRAL_DIRECTORY_SIGNATURE.to_le_bytes()
                );
                assert_eq!(&footer[4..8], &[0, 0, 0, 0]);
                assert_eq!(
                    u16::from_le_bytes(footer[8..10].try_into().unwrap()),
                    count as u16
                );
                assert_eq!(
                    u16::from_le_bytes(footer[10..12].try_into().unwrap()),
                    count as u16
                );
                assert_eq!(
                    u32::from_le_bytes(footer[12..16].try_into().unwrap()),
                    central_size as u32
                );
                assert_eq!(u32::from_le_bytes(footer[16..20].try_into().unwrap()), 0);
                continue;
            }

            // zip64 end record (56 B) + locator (20 B) + regular end (22 B).
            assert_eq!(footer.len(), 56 + 20 + 22);
            assert_eq!(
                &footer[0..4],
                &ZIP64_END_OF_CENTRAL_DIRECTORY_SIGNATURE.to_le_bytes()
            );
            assert_eq!(u64::from_le_bytes(footer[4..12].try_into().unwrap()), 44);
            assert_eq!(u16::from_le_bytes(footer[12..14].try_into().unwrap()), 45);
            assert_eq!(u16::from_le_bytes(footer[14..16].try_into().unwrap()), 45);
            assert_eq!(&footer[16..24], &[0u8; 8]);
            assert_eq!(
                u64::from_le_bytes(footer[24..32].try_into().unwrap()),
                count as u64
            );
            assert_eq!(
                u64::from_le_bytes(footer[32..40].try_into().unwrap()),
                count as u64
            );
            assert_eq!(
                u64::from_le_bytes(footer[40..48].try_into().unwrap()),
                central_size
            );
            assert_eq!(u64::from_le_bytes(footer[48..56].try_into().unwrap()), 0);

            assert_eq!(
                &footer[56..60],
                &ZIP64_END_OF_CENTRAL_DIRECTORY_LOCATOR_SIGNATURE.to_le_bytes()
            );
            assert_eq!(u32::from_le_bytes(footer[60..64].try_into().unwrap()), 0);
            assert_eq!(
                u64::from_le_bytes(footer[64..72].try_into().unwrap()),
                central_size,
                "zip64 end record offset"
            );
            assert_eq!(u32::from_le_bytes(footer[72..76].try_into().unwrap()), 1);

            // Go keeps the real (in-range) values in the regular end record.
            let eocd = &footer[76..];
            assert_eq!(
                &eocd[0..4],
                &END_OF_CENTRAL_DIRECTORY_SIGNATURE.to_le_bytes()
            );
            assert_eq!(
                u16::from_le_bytes(eocd[8..10].try_into().unwrap()),
                u16::MAX
            );
            assert_eq!(
                u16::from_le_bytes(eocd[10..12].try_into().unwrap()),
                u16::MAX
            );
            assert_eq!(
                u32::from_le_bytes(eocd[12..16].try_into().unwrap()),
                central_size as u32
            );
            assert_eq!(u32::from_le_bytes(eocd[16..20].try_into().unwrap()), 0);
            assert_eq!(u16::from_le_bytes(eocd[20..22].try_into().unwrap()), 0);
        }
    }

    #[test]
    fn a_single_zip64_entry_forces_the_zip64_end_record() {
        // Go 1.27: `usedZip64` alone is enough, even though every end-record
        // value fits in 32 bits; the regular end record keeps those values.
        let mut writer = GoZipWriter::new(Vec::new());
        writer.entries.push(synthetic_entry("a", 10, UINT32_MAX, 0));
        let bytes = writer.finish().unwrap();

        let footer = footer(&bytes);
        assert_eq!(footer.len(), 98);
        assert_eq!(
            &footer[0..4],
            &ZIP64_END_OF_CENTRAL_DIRECTORY_SIGNATURE.to_le_bytes()
        );
        assert_eq!(u64::from_le_bytes(footer[24..32].try_into().unwrap()), 1);
        let central_size = 46 + 1 + 12;
        assert_eq!(
            u64::from_le_bytes(footer[40..48].try_into().unwrap()),
            central_size
        );
        let eocd = &footer[76..];
        assert_eq!(u16::from_le_bytes(eocd[8..10].try_into().unwrap()), 1);
        assert_eq!(
            u32::from_le_bytes(eocd[12..16].try_into().unwrap()),
            central_size as u32
        );
    }

    /// Whole 65,535-entry archive: Go switches to the zip64 end record at
    /// `records >= 0xFFFF`, so this is the smallest archive that exercises the
    /// archive-level zip64 footer.
    ///
    /// `tests/fixtures/gozip/golden_zip64_65535.zip.gz` is the Go 1.27.4
    /// `archive/zip` output (gzipped to keep the 7.3 MiB archive out of the
    /// tree) for 65,535 empty entries named "" with `mtime=1700000000`, mode
    /// `0644` and `Method=Deflate` — the same headers this test builds through
    /// `add_reader`. Regenerate with the program described in this module's
    /// zip64 tests and `gzip -9 -n`.
    ///
    /// Ignored: every entry starts its own level-1 encoder, whose 1 MiB hash
    /// table makes 65,535 tiny entries take ~30 s in a debug build. The fast
    /// `zip64_end_record_triggers_at_go_entry_limit` test covers the footer
    /// decision; run this one with
    /// `cargo test -p ferrobase-jobs --lib -- --ignored archive_with_65535`.
    #[cfg(unix)]
    #[test]
    #[ignore = "65,535 level-1 encoders take ~30 s in a debug build"]
    fn archive_with_65535_entries_is_byte_identical_to_go() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a");
        fs::write(&path, b"").unwrap();
        let file = fs::OpenOptions::new().write(true).open(&path).unwrap();
        file.set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000))
            .unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        let metadata = fs::metadata(&path).unwrap();

        let mut writer = GoZipWriter::new(Vec::new());
        for _ in 0..u16::MAX {
            let mut empty = Cursor::new(Vec::new());
            writer.add_reader("", &metadata, &mut empty).unwrap();
        }
        let bytes = writer.finish().unwrap();

        let compressed = fs::read(format!(
            "{}/tests/fixtures/gozip/golden_zip64_65535.zip.gz",
            env!("CARGO_MANIFEST_DIR")
        ))
        .unwrap();
        let mut golden = Vec::new();
        flate2::read::GzDecoder::new(compressed.as_slice())
            .read_to_end(&mut golden)
            .unwrap();
        assert_eq!(
            bytes.len(),
            golden.len(),
            "archive length (first difference at {:?})",
            bytes.iter().zip(&golden).position(|(a, b)| a != b)
        );
        assert_eq!(bytes, golden, "archive bytes");

        // Still readable by a third-party reader. (The `zip` crate keys entries
        // by name, so the fixture's 65,535 identical empty names collapse to
        // one map slot; the central directory itself was verified above.)
        zip::ZipArchive::new(Cursor::new(bytes)).unwrap();
    }

    /// End-to-end zip64 archive (one entry over 4 GiB, then a small trailing
    /// entry whose offset also overflows the 32-bit field).
    ///
    /// Ignored by default: it deflates 4 GiB and needs ~5 MiB of disk. The
    /// expected bytes were produced by Go 1.26.4 with the same tree, using the
    /// PocketBase `copyDirToZip` code path (`zip.FileInfoHeader` +
    /// `CreateHeader` + `flate.NewWriter(out, flate.BestSpeed)`), with mtimes
    /// `1700000000` and mode `0644`:
    ///
    /// ```text
    /// a-small.txt  "alpha\n"
    /// b-big.bin    4294967296 zero bytes (sparse on disk)
    /// c-small.txt  "omega\n"
    /// ```
    ///
    /// Run with `cargo test -p ferrobase-jobs --lib -- --ignored zip64_over_4gib`.
    #[cfg(unix)]
    #[test]
    #[ignore = "deflates a 4 GiB entry (~5 s release, ~5 min debug)"]
    fn zip64_over_4gib_matches_go_and_restores() {
        use std::os::unix::fs::PermissionsExt;

        const MTIME: u64 = 1_700_000_000;
        // sha256/size of the Go 1.27.4 archive for this exact tree.
        const GO_SHA256: &str = "903d5f805b1a2169919b998dc2d136d70d1882806416633d2c9f18d1a4445cce";
        const GO_SIZE: usize = 4_244_096;
        const BIG_SIZE: u64 = 4 * 1024 * 1024 * 1024;

        let dir = tempfile::tempdir().unwrap();
        let big = dir.path().join("b-big.bin");
        let file = File::create(&big).unwrap();
        file.set_len(BIG_SIZE).unwrap();
        drop(file);
        fs::write(dir.path().join("a-small.txt"), b"alpha\n").unwrap();
        fs::write(dir.path().join("c-small.txt"), b"omega\n").unwrap();
        for name in ["a-small.txt", "b-big.bin", "c-small.txt"] {
            let path = dir.path().join(name);
            let file = fs::OpenOptions::new().write(true).open(&path).unwrap();
            file.set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(MTIME))
                .unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        }

        let mut writer = GoZipWriter::new(Vec::new());
        writer.add_dir(dir.path(), &[]).unwrap();
        let bytes = writer.finish().unwrap();

        if let Ok(path) = std::env::var("FERROBASE_GO_ZIP64_ARCHIVE") {
            let go = fs::read(path).unwrap();
            eprintln!(
                "rust len={} go len={} first_diff={:?}",
                bytes.len(),
                go.len(),
                bytes.iter().zip(&go).position(|(a, b)| a != b)
            );
        }
        let digest = {
            use sha2::{Digest, Sha256};
            format!("{:x}", Sha256::digest(&bytes))
        };
        assert_eq!(
            (digest.as_str(), bytes.len()),
            (GO_SHA256, GO_SIZE),
            "zip64 archive bytes"
        );
        assert_eq!(
            &bytes[bytes.len() - 98..bytes.len() - 94],
            &ZIP64_END_OF_CENTRAL_DIRECTORY_SIGNATURE.to_le_bytes(),
            "zip64 end record present"
        );

        // Restorability: the archive opens with the `zip` crate and every
        // entry (including the >4 GiB one) has the right size and CRC.
        let mut archive = zip::ZipArchive::new(Cursor::new(bytes)).unwrap();
        let mut names: Vec<String> = archive.file_names().map(str::to_owned).collect();
        names.sort();
        assert_eq!(
            names,
            vec![
                "a-small.txt".to_owned(),
                "b-big.bin".to_owned(),
                "c-small.txt".to_owned()
            ]
        );

        let mut small = Vec::new();
        archive
            .by_name("c-small.txt")
            .unwrap()
            .read_to_end(&mut small)
            .unwrap();
        assert_eq!(small, b"omega\n");

        let big_entry = archive.by_name("b-big.bin").unwrap();
        assert_eq!(big_entry.size(), BIG_SIZE);
        let mut prefix = [0u8; 8];
        big_entry.take(8).read_exact(&mut prefix).unwrap();
        assert_eq!(prefix, [0u8; 8]);
    }
}
