//! Mime type detection and PocketBase-compatible serving helpers.
//!
//! PocketBase stores the *detected* content type of an upload (it ignores the
//! client-declared `Content-Type`), stores it in a `<filename>.attrs` sidecar
//! and later uses it to decide between `inline` and `attachment`
//! `Content-Disposition` values. The helpers in this module reproduce that
//! behavior without performing any HTTP work:
//!
//! - [`detect_content_type`] uses magic bytes (`infer`), then a UTF-8 text
//!   heuristic, then falls back to `application/octet-stream`;
//! - [`detect_content_type_with_name`] additionally uses the filename
//!   extension (`mime_guess`) to recover specific types that magic bytes
//!   cannot distinguish (`.docx` vs `.zip`, `.svg`, ...);
//! - [`mime_allowed`] implements the `mimeTypes` field validator;
//! - [`serve_content_type`], [`content_disposition`] and the header constants
//!   implement `tools/filesystem/filesystem.go:Serve`.

use std::path::Path;

/// Fallback content type for unknown binary data.
pub const OCTET_STREAM: &str = "application/octet-stream";

/// Content type used for uploads that look like UTF-8 text.
pub const TEXT_PLAIN: &str = "text/plain";

/// Content types for which PocketBase generates (and serves) thumbnails.
///
/// This is the exact list from `apis/file.go:imageContentTypes`. Note that
/// `image/bmp` and `image/tiff` are *not* thumbnail-able through the files API
/// even though the thumbnail encoder supports them.
pub const IMAGE_CONTENT_TYPES: [&str; 5] = [
    "image/png",
    "image/jpg",
    "image/jpeg",
    "image/gif",
    "image/webp",
];

/// Content types served with `Content-Disposition: inline` (exact list from
/// `tools/filesystem/filesystem.go:inlineServeContentTypes`).
pub const INLINE_SERVE_CONTENT_TYPES: &[&str] = &[
    // image
    "image/png",
    "image/jpg",
    "image/jpeg",
    "image/jxl",
    "image/gif",
    "image/webp",
    "image/x-icon",
    "image/bmp",
    // video
    "video/webm",
    "video/mp4",
    "video/3gpp",
    "video/quicktime",
    "video/x-ms-wmv",
    // audio
    "audio/basic",
    "audio/aiff",
    "audio/mpeg",
    "audio/midi",
    "audio/mp3",
    "audio/wave",
    "audio/wav",
    "audio/x-wav",
    "audio/x-mpeg",
    "audio/x-m4a",
    "audio/aac",
    // document
    "application/pdf",
    "application/x-pdf",
];

/// Extension overrides used when serving a file, so that browsers render
/// otherwise ambiguous types correctly (see PocketBase's
/// `manualExtensionContentTypes`).
pub const MANUAL_EXTENSION_CONTENT_TYPES: &[(&str, &str)] = &[
    (".svg", "image/svg+xml"),
    (".css", "text/css"),
    (".js", "text/javascript"),
    (".mjs", "text/javascript"),
    (
        ".xlsx",
        "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
    ),
    (
        ".docx",
        "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
    ),
    (
        ".pptx",
        "application/vnd.openxmlformats-officedocument.presentationml.presentation",
    ),
];

/// Default `Content-Security-Policy` set when serving stored files.
pub const SERVED_CONTENT_SECURITY_POLICY: &str =
    "default-src 'none'; media-src 'self'; style-src 'unsafe-inline'; sandbox";

/// Default `Cache-Control` set when serving stored files (30 days, with
/// background revalidation after one day).
pub const SERVED_CACHE_CONTROL: &str = "max-age=2592000, stale-while-revalidate=86400";

/// Maximum number of leading bytes inspected by content detection.
///
/// Go's `mimetype` package reads at most 4096 bytes (`defaultLimit`).
const DETECTION_SNIFF_LEN: usize = 4096;

/// Number of leading bytes used for the charset decisions.
///
/// Go's `mimetype` charset helpers inspect `in[:min(len(in), 1024)]`.
const CHARSET_SNIFF_LEN: usize = 1024;

/// The PNG signature shared by `image/png` and its APNG child type.
const PNG_SIGNATURE: &[u8] = &[0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A];

/// The ZIP local-file-header signature (`mimetype`'s `zipLocalFileHeader`).
const ZIP_LOCAL_HEADER: &[u8] = b"PK\x03\x04";

/// Detects the content type of `bytes` the way PocketBase v0.42.3 does.
///
/// PocketBase stores `mimetype.Detect(content).String()` verbatim in the
/// `.attrs` sidecar (`user.content_type`) and later serves that string (with a
/// handful of extension overrides). The upload filename and the
/// client-declared `Content-Type` are *not* part of the decision; this
/// function reproduces that content-only behaviour for the formats Ferrobase
/// recognizes:
///
/// - PocketBase-specific containers are matched with ports of the
///   `mimetype v1.4.16` signatures that `infer` does not reproduce: the ZIP
///   container and its Office/ODF/EPUB/APK/JAR/KMZ/Visio children, Ogg
///   audio/video, animated PNG and the EOT font header;
/// - every other binary format is matched with `infer` and its MIME string is
///   normalized to the exact string `mimetype` reports where the two libraries
///   disagree (`audio/x-wav` becomes `audio/wav`, `image/vnd.microsoft.icon`
///   becomes `image/x-icon`, ...);
/// - payloads without a binary signature go through the ported `mimetype`
///   text subtree, so `text/html`, `text/xml`, `application/json`, `text/csv`,
///   `image/svg+xml`, shell scripts and friends keep `mimetype`'s type *and*
///   its charset parameter;
/// - unrecognized data is [`OCTET_STREAM`].
///
/// # Known deviations
///
/// These are formats outside the set PocketBase detects with `mimetype
/// v1.4.16` in a way Ferrobase can reproduce without a full signature port. The
/// list is deliberately explicit so a future ticket can close an entry:
///
/// - `infer`-only formats (CR2, LLVM bitcode, QEMU images, OpenRaster, X.509
///   certificates, PAR2, bzip3, DSF, LZ4, Unix `ar`, `.Z`, Opus frames outside
///   Ogg) keep `infer`'s MIME where PocketBase would store
///   `application/octet-stream`.
/// - OLE storage subtypes are only split where `infer` splits them
///   (`doc`/`xls`/`ppt`); `msi`, `msg` and `pub` stay
///   `application/x-ole-storage` instead of PocketBase's specific type.
/// - The `mimetype` XML sub-tree (RSS, Atom, KML, GPX, XLIFF, COLLADA, ...),
///   Netpbm, RFC 822, GEDCOM and the JSON sub-types (GeoJSON, HAR, glTF,
///   CycloneDX, NDJSON-in-XML) are not ported; those payloads fall back to the
///   parent type (`text/xml`/`text/plain`/`application/json`).
/// - `detect_extension` still uses `infer`'s extension labels, so an
///   extensionless upload of a PocketBase-only container (`.jar`, `.apk`,
///   `.ott`, animated PNG) can keep a generic `.zip`/`.png` extension.
pub fn detect_content_type(bytes: &[u8]) -> String {
    let prefix = sniff(bytes);
    if let Some(mime) = pocketbase_binary_content_type(prefix) {
        return mime;
    }
    if let Some(kind) = infer::get(prefix)
        && !is_textual_infer_mime(kind.mime_type())
    {
        return normalize_infer_content_type(&kind);
    }
    detect_text_content_type(bytes).unwrap_or_else(|| OCTET_STREAM.to_string())
}

/// Detects an upload content type.
///
/// PocketBase ignores the filename when it decides the stored content type
/// (`mimetype.Detect` only sees the bytes), so this is now an alias of
/// [`detect_content_type`]. It is kept for source compatibility: callers that
/// pass a filename still get the PocketBase-compatible, content-only result.
pub fn detect_content_type_with_name(bytes: &[u8], _filename: &str) -> String {
    detect_content_type(bytes)
}

/// Matches the containers whose `mimetype` tree differs from `infer`.
///
/// The ordering mirrors `mimetype`'s root detectors: ZIP (including every
/// ZIP-backed document type) first, then Ogg, PNG/APNG and the EOT header.
fn pocketbase_binary_content_type(bytes: &[u8]) -> Option<String> {
    if bytes.is_empty() {
        return None;
    }
    if is_zip_archive(bytes) {
        return Some(zip_content_type(bytes).to_string());
    }
    if bytes.starts_with(b"OggS\x00") {
        return Some(ogg_content_type(bytes).to_string());
    }
    if bytes.starts_with(PNG_SIGNATURE) {
        let mime = if is_apng(bytes) {
            "image/apng"
        } else {
            "image/png"
        };
        return Some(mime.to_string());
    }
    // Go checks `gzip` before its PE/EOT checks and only needs the two magic
    // bytes (its detector does not require compression method 8).
    if bytes.starts_with(&[0x1F, 0x8B]) {
        return Some("application/gzip".to_string());
    }
    if is_eot(bytes) {
        return Some("application/vnd.ms-fontobject".to_string());
    }
    if is_ttc(bytes) {
        return Some("font/collection".to_string());
    }
    None
}

/// `true` when `infer` reports a textual type that the ported `mimetype` text
/// subtree handles more precisely (type and charset).
fn is_textual_infer_mime(mime: &str) -> bool {
    mime.starts_with("text/") || mime == "application/json"
}

/// Maps `infer`'s MIME string to the exact string `mimetype` would report.
///
/// Only the formats where the two signature databases disagree are listed;
/// everything else keeps `infer`'s (already matching) string. The font entries
/// need `infer`'s extension label because both `ttf`/`otf` and
/// `woff`/`woff2` share one MIME string in `infer`'s table.
fn normalize_infer_content_type(kind: &infer::Type) -> String {
    let mime = match kind.mime_type() {
        // Java class files: `mimetype` uses the historical applet type.
        "application/java" => "application/x-java-applet",
        "application/x-nintendo-nes-rom" => "application/vnd.nintendo.snes.rom",
        "application/x-google-chrome-extension" => "application/x-chrome-extension",
        "application/x-lzip" => "application/lzip",
        // Icons.
        "image/vnd.microsoft.icon" => "image/x-icon",
        "image/vnd.ms-photo" => "image/jxr",
        // Video aliases: `mimetype` reports the canonical Matroska name and
        // folds ASF/WMV into the `x-ms-asf` container.
        "video/x-matroska" => "video/matroska",
        "video/x-ms-wmv" => "video/x-ms-asf",
        // Audio aliases.
        "audio/m4a" => "audio/x-m4a",
        "audio/x-flac" => "audio/flac",
        "audio/x-wav" => "audio/wav",
        "audio/x-aiff" => "audio/aiff",
        "audio/x-ape" => "audio/ape",
        // Rich text lives inside `mimetype`'s text/plain subtree.
        "application/rtf" => "text/rtf",
        // Web fonts: `infer` shares one MIME per pair, `mimetype` splits by
        // signature.
        "application/font-woff" => {
            if kind.extension() == "woff2" {
                "font/woff2"
            } else {
                "font/woff"
            }
        }
        "application/font-sfnt" => {
            if kind.extension() == "otf" {
                "font/otf"
            } else {
                "font/ttf"
            }
        }
        other => other,
    };
    mime.to_string()
}

/// `true` for the ZIP signatures `mimetype` accepts (`PK\x03\x04`,
/// `PK\x05\x06`, `PK\x07\x08`). `infer` also accepts a WinZip marker; that
/// form is not part of the PocketBase signature table.
fn is_zip_archive(bytes: &[u8]) -> bool {
    bytes.len() > 3
        && bytes[0] == 0x50
        && bytes[1] == 0x4B
        && matches!(bytes[2], 0x03 | 0x05 | 0x07)
        && matches!(bytes[3], 0x04 | 0x06 | 0x08)
}

/// Detects the ZIP-backed document type (`mimetype`'s `zip` subtree order).
///
/// This is the content-based replacement for the old filename-extension
/// heuristic: PocketBase recognizes DOCX/XLSX/PPTX/EPUB/APK/JAR/ODF/KMZ/Visio
/// by inspecting the archive entries themselves, so the stored type no longer
/// depends on what the client named the upload.
fn zip_content_type(bytes: &[u8]) -> &'static str {
    // Order copied from `mimetype` v1.4.16 `tree.go`.
    if zip_msoxml(bytes, b"word/") {
        return "application/vnd.openxmlformats-officedocument.wordprocessingml.document";
    }
    if zip_msoxml(bytes, b"ppt/") {
        return "application/vnd.openxmlformats-officedocument.presentationml.presentation";
    }
    if zip_msoxml(bytes, b"xl/") {
        return "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet";
    }
    if starts_at(bytes, 30, b"mimetypeapplication/epub+zip") {
        return "application/epub+zip";
    }
    if zip_is_apk(bytes) {
        return "application/vnd.android.package-archive";
    }
    if zip_is_jar(bytes) {
        return "application/java-archive";
    }
    if let Some(odf) = zip_open_document_type(bytes) {
        return odf;
    }
    if zip_has(bytes, &[ZipEntry::Exact(b"doc.kml")], 100) {
        return "application/vnd.google-earth.kmz";
    }
    if zip_msoxml(bytes, b"visio/") {
        return "application/vnd.ms-visio.drawing.main+xml";
    }
    "application/zip"
}

/// One entry predicate of the ported `mimetype` `zipEntries` matcher.
enum ZipEntry {
    /// Matches the whole entry name.
    Exact(&'static [u8]),
    /// Matches the entry-name prefix (a directory inside the archive).
    Directory(&'static [u8]),
}

/// Ported `mimetype` `zipIterator`.
///
/// Go's iterator searches for the next local-file-header signature, advances
/// 26 bytes to the name-length field, skips the extra-field length and returns
/// the entry name. It intentionally does not validate the rest of the header.
struct ZipIterator<'a> {
    data: &'a [u8],
    position: usize,
}

impl<'a> ZipIterator<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, position: 0 }
    }

    fn next(&mut self) -> Option<&'a [u8]> {
        let found = find_subslice(&self.data[self.position..], ZIP_LOCAL_HEADER)?;
        let signature = self.position + found;
        let name_length = read_u16_le(self.data, signature + 26)? as usize;
        // Go advances over the extra-field length without reading it.
        let name_start = signature + 30;
        if name_start + name_length > self.data.len() {
            self.position = self.data.len();
            return None;
        }
        self.position = name_start;
        Some(&self.data[name_start..name_start + name_length])
    }
}

/// Ported `mimetype` `zipHas`.
fn zip_has(data: &[u8], entries: &[ZipEntry], stop_after: usize) -> bool {
    let mut iterator = ZipIterator::new(data);
    for _ in 0..stop_after {
        let Some(name) = iterator.next() else {
            break;
        };
        if name.is_empty() {
            break;
        }
        let matched = entries.iter().any(|entry| match entry {
            ZipEntry::Exact(expected) => name == *expected,
            ZipEntry::Directory(prefix) => name.starts_with(prefix),
        });
        if matched {
            return true;
        }
    }
    false
}

/// Ported `mimetype` `msoxml`: OOXML/Visio archives must start with a
/// container-plumbing entry and contain the product directory.
fn zip_msoxml(data: &[u8], directory: &[u8]) -> bool {
    let mut iterator = ZipIterator::new(data);
    for index in 0..100 {
        let Some(name) = iterator.next() else {
            break;
        };
        if name.is_empty() {
            break;
        }
        if name.starts_with(directory) {
            return true;
        }
        if index == 0 {
            let allowed = name == b"[Content_Types].xml"
                || name.starts_with(b"_rels/")
                || name.starts_with(b"docProps/")
                || name.starts_with(b"customXml/")
                || name.starts_with(b"[trash]/");
            if !allowed {
                return false;
            }
        }
    }
    false
}

/// Ported `mimetype` `APK` detector, including the Zipflinger quirk.
fn zip_is_apk(data: &[u8]) -> bool {
    if is_zipflinger_virtual_entry(data) {
        return true;
    }
    zip_has(
        data,
        &[
            ZipEntry::Exact(b"AndroidManifest.xml"),
            ZipEntry::Exact(b"META-INF/com/android/build/gradle/app-metadata.properties"),
            ZipEntry::Exact(b"classes.dex"),
            ZipEntry::Exact(b"resources.arsc"),
            ZipEntry::Directory(b"res/drawable"),
        ],
        100,
    )
}

/// Ported `mimetype` `JAR` detector (executable flag or `META-INF` entry).
fn zip_is_jar(data: &[u8]) -> bool {
    is_executable_jar(data)
        || zip_has(
            data,
            &[
                ZipEntry::Exact(b"META-INF/"),
                ZipEntry::Exact(b"META-INF/MANIFEST.MF"),
            ],
            1,
        )
}

/// Ported `mimetype` `executableJar`.
fn is_executable_jar(data: &[u8]) -> bool {
    let Some(extra_length) = read_u16_le(data, 26) else {
        return false;
    };
    let cafe = 30 + usize::from(extra_length);
    read_u16_le(data, cafe) == Some(0xCAFE)
}

/// Ported `mimetype` `zipIterator.skipZipflingerEntry`.
///
/// A Zipflinger virtual entry is an empty local header (zero method, CRC,
/// sizes and name). Go reads those fields from fixed absolute offsets rather
/// than from the signature position, which this port preserves.
fn is_zipflinger_virtual_entry(bytes: &[u8]) -> bool {
    if !bytes
        .windows(ZIP_LOCAL_HEADER.len())
        .any(|window| window == ZIP_LOCAL_HEADER)
    {
        return false;
    }
    // fields[0..2] = compression method, 6..10 = CRC32,
    // 10..14 = compressed size, 14..18 = uncompressed size, 18..20 = name len.
    read_u16_le(bytes, 8) == Some(0)
        && read_u32_le(bytes, 14) == Some(0)
        && read_u32_le(bytes, 18) == Some(0)
        && read_u32_le(bytes, 22) == Some(0)
        && read_u16_le(bytes, 26) == Some(0)
}

/// Ported `mimetype` OpenDocument/OpenOffice ZIP detectors.
fn zip_open_document_type(bytes: &[u8]) -> Option<&'static str> {
    if starts_at(
        bytes,
        30,
        b"mimetypeapplication/vnd.oasis.opendocument.text",
    ) {
        return Some(
            if starts_at(
                bytes,
                30,
                b"mimetypeapplication/vnd.oasis.opendocument.text-template",
            ) {
                "application/vnd.oasis.opendocument.text-template"
            } else {
                "application/vnd.oasis.opendocument.text"
            },
        );
    }
    if starts_at(
        bytes,
        30,
        b"mimetypeapplication/vnd.oasis.opendocument.spreadsheet",
    ) {
        return Some(
            if starts_at(
                bytes,
                30,
                b"mimetypeapplication/vnd.oasis.opendocument.spreadsheet-template",
            ) {
                "application/vnd.oasis.opendocument.spreadsheet-template"
            } else {
                "application/vnd.oasis.opendocument.spreadsheet"
            },
        );
    }
    if starts_at(
        bytes,
        30,
        b"mimetypeapplication/vnd.oasis.opendocument.presentation",
    ) {
        return Some(
            if starts_at(
                bytes,
                30,
                b"mimetypeapplication/vnd.oasis.opendocument.presentation-template",
            ) {
                "application/vnd.oasis.opendocument.presentation-template"
            } else {
                "application/vnd.oasis.opendocument.presentation"
            },
        );
    }
    if starts_at(
        bytes,
        30,
        b"mimetypeapplication/vnd.oasis.opendocument.graphics",
    ) {
        return Some(
            if starts_at(
                bytes,
                30,
                b"mimetypeapplication/vnd.oasis.opendocument.graphics-template",
            ) {
                "application/vnd.oasis.opendocument.graphics-template"
            } else {
                "application/vnd.oasis.opendocument.graphics"
            },
        );
    }
    if starts_at(
        bytes,
        30,
        b"mimetypeapplication/vnd.oasis.opendocument.formula",
    ) {
        return Some("application/vnd.oasis.opendocument.formula");
    }
    if starts_at(
        bytes,
        30,
        b"mimetypeapplication/vnd.oasis.opendocument.chart",
    ) {
        return Some("application/vnd.oasis.opendocument.chart");
    }
    if starts_at(bytes, 30, b"mimetypeapplication/vnd.sun.xml.calc") {
        return Some("application/vnd.sun.xml.calc");
    }
    None
}

/// Ported `mimetype` Ogg audio/video split.
fn ogg_content_type(bytes: &[u8]) -> &'static str {
    if bytes.len() >= 37 {
        let codec = &bytes[28..];
        if codec.starts_with(b"\x7fFLAC")
            || codec.starts_with(b"\x01vorbis")
            || codec.starts_with(b"OpusHead")
            || codec.starts_with(b"Speex   ")
        {
            return "audio/ogg";
        }
        if codec.starts_with(b"\x80theora")
            || codec.starts_with(b"fishead\x00")
            || codec.starts_with(b"\x01video\x00\x00\x00")
        {
            return "video/ogg";
        }
    }
    "application/ogg"
}

/// Ported `mimetype` `Apng`: an `acTL` chunk must precede any `IDAT` chunk.
fn is_apng(bytes: &[u8]) -> bool {
    let mut offset = PNG_SIGNATURE.len();
    for _ in 0..32 {
        let Some(length) = read_u32_be(bytes, offset) else {
            return false;
        };
        let Some(chunk) = bytes.get(offset + 4..offset + 8) else {
            return false;
        };
        if chunk == b"acTL" {
            return true;
        }
        if chunk == b"IDAT" {
            return false;
        }
        let Some(next) = offset
            .checked_add(length as usize)
            .and_then(|value| value.checked_add(12))
        else {
            return false;
        };
        if next > bytes.len() {
            return false;
        }
        offset = next;
    }
    false
}

/// Ported `mimetype` `Eot` header check.
fn is_eot(bytes: &[u8]) -> bool {
    bytes.len() > 35
        && &bytes[34..36] == b"LP"
        && matches!(
            &bytes[8..11],
            b"\x02\x00\x01" | b"\x01\x00\x00" | b"\x02\x00\x02"
        )
}

/// Ported `mimetype` `Ttc` header check (TrueType collection).
fn is_ttc(bytes: &[u8]) -> bool {
    bytes.len() > 7
        && bytes.starts_with(b"ttcf")
        && matches!(&bytes[4..8], b"\x00\x01\x00\x00" | b"\x00\x02\x00\x00")
}

fn read_u16_le(bytes: &[u8], offset: usize) -> Option<u16> {
    let slice = bytes.get(offset..offset + 2)?;
    Some(u16::from_le_bytes([slice[0], slice[1]]))
}

fn read_u32_le(bytes: &[u8], offset: usize) -> Option<u32> {
    let slice = bytes.get(offset..offset + 4)?;
    Some(u32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]))
}

fn read_u32_be(bytes: &[u8], offset: usize) -> Option<u32> {
    let slice = bytes.get(offset..offset + 4)?;
    Some(u32::from_be_bytes([slice[0], slice[1], slice[2], slice[3]]))
}

fn starts_at(bytes: &[u8], offset: usize, signature: &[u8]) -> bool {
    bytes.get(offset..offset + signature.len()) == Some(signature)
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() {
        return Some(0);
    }
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

/// Detects a file extension (with the leading dot) from `bytes`, mirroring
/// Go's `detectExtension` which uses `mimetype.DetectReader(...).Extension()`.
///
/// Returns `None` for binary data without a known magic signature (unknown
/// data keeps no extension, like Go's `application/octet-stream` root type).
pub fn detect_extension(bytes: &[u8]) -> Option<String> {
    if let Some(kind) = infer::get(sniff(bytes)) {
        let extension = kind.extension();
        if !extension.is_empty() {
            return Some(format!(".{extension}"));
        }
    }
    let detected = detect_text_content_type(bytes)?;
    let extension = match detected.as_str() {
        "text/html" => ".html",
        "text/xml" => ".xml",
        "application/json" => ".json",
        _ => ".txt",
    };
    Some(extension.to_string())
}

/// Returns the mime type without parameters, trimmed and lowercased.
pub fn normalize_mime(content_type: &str) -> String {
    content_type
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase()
}

/// Returns `true` when `content_type` is one of [`IMAGE_CONTENT_TYPES`].
pub fn is_image_content_type(content_type: &str) -> bool {
    let normalized = normalize_mime(content_type);
    IMAGE_CONTENT_TYPES.contains(&normalized.as_str())
}

/// Alias table used to compare mime types the way PocketBase's
/// `mimetype.MIME.Is` does (exact match or a known alias).
const MIME_ALIASES: [(&str, &str); 6] = [
    ("image/jpg", "image/jpeg"),
    ("image/pjpeg", "image/jpeg"),
    ("image/x-png", "image/png"),
    ("application/x-javascript", "text/javascript"),
    ("application/javascript", "text/javascript"),
    ("application/x-pdf", "application/pdf"),
];

fn canonical_mime(normalized: &str) -> &str {
    for (alias, canonical) in MIME_ALIASES {
        if normalized == alias {
            return canonical;
        }
    }
    normalized
}

/// Compares two mime types, ignoring parameters/casing and honoring the alias
/// table (`image/jpg` equals `image/jpeg`, ...).
pub fn mime_type_matches(actual: &str, expected: &str) -> bool {
    let actual = normalize_mime(actual);
    let expected = normalize_mime(expected);
    actual == expected || canonical_mime(&actual) == canonical_mime(&expected)
}

/// Implements PocketBase's `mimeTypes` field validation.
///
/// An empty allow-list means "no restriction" (the field validator is only
/// applied when the list is non-empty).
pub fn mime_allowed(actual: &str, allowed: &[String]) -> bool {
    if allowed.is_empty() {
        return true;
    }
    allowed
        .iter()
        .any(|expected| mime_type_matches(actual, expected))
}

/// Returns `true` when `content_type` is served with `Content-Disposition:
/// inline`.
pub fn is_inline_serve_content_type(content_type: &str) -> bool {
    let normalized = normalize_mime(content_type);
    INLINE_SERVE_CONTENT_TYPES.contains(&normalized.as_str())
}

/// Returns the `Content-Type` that PocketBase sends for a stored file.
///
/// PocketBase serves the `.attrs` content type verbatim (only overriding a
/// handful of extensions, see [`MANUAL_EXTENSION_CONTENT_TYPES`]) and never
/// appends a charset at serve time: textual uploads are already stored as
/// `text/plain; charset=utf-8` (or `text/plain` for a zero-byte upload, exactly
/// as PocketBase's `mimetype` detection reports them).
pub fn serve_content_type(file_key: &str, stored_content_type: &str) -> String {
    if let Some(extension) = extension_of(file_key)
        && let Some((_, forced)) = MANUAL_EXTENSION_CONTENT_TYPES
            .iter()
            .find(|(candidate, _)| *candidate == extension)
    {
        return (*forced).to_string();
    }
    stored_content_type.to_string()
}

/// Builds the `Content-Disposition` header value used by PocketBase.
///
/// The disposition is `inline` for the content types in
/// [`INLINE_SERVE_CONTENT_TYPES`] unless `force_download` is set; the filename
/// is escaped like Go's `strconv.Quote` (the same function PocketBase uses).
pub fn content_disposition(filename: &str, force_download: bool, content_type: &str) -> String {
    let disposition = if !force_download && is_inline_serve_content_type(content_type) {
        "inline"
    } else {
        "attachment"
    };
    format!("{disposition}; filename={}", go_quote(filename))
}

/// Encodes a filename for an RFC 5987 `filename*=UTF-8''...` parameter.
///
/// PocketBase itself only sends the `strconv.Quote`-escaped `filename`
/// parameter; this helper exists for clients that need the extended form.
pub fn encode_rfc5987_filename(filename: &str) -> String {
    use percent_encoding::{NON_ALPHANUMERIC, utf8_percent_encode};
    format!("UTF-8''{}", utf8_percent_encode(filename, NON_ALPHANUMERIC))
}

/// Quotes a string exactly like Go's `strconv.Quote` for printable text.
fn go_quote(value: &str) -> String {
    let mut out = String::with_capacity(value.len() + 2);
    out.push('"');
    for c in value.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c.is_control() => {
                if (c as u32) < 0x80 {
                    out.push_str(&format!("\\x{:02x}", c as u32));
                } else {
                    out.push_str(&format!("\\u{:04x}", c as u32));
                }
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

fn sniff(bytes: &[u8]) -> &[u8] {
    let len = bytes.len().min(DETECTION_SNIFF_LEN);
    &bytes[..len]
}

/// Detects the content type of a payload that has no binary signature,
/// mirroring the `text/plain` subtree of Go's `mimetype` tree.
///
/// Returns `None` when Go's binary-data check rejects the payload (it contains
/// a byte in `0x00..=0x08`, `0x0B`, `0x0E..=0x1A` or `0x1C..=0x1F`).
fn detect_text_content_type(bytes: &[u8]) -> Option<String> {
    if !mimetype_text(bytes) {
        return None;
    }
    let subtype = pocketbase_text_subtype(sniff(bytes));
    Some(match subtype {
        TEXT_PLAIN => with_charset(TEXT_PLAIN, plain_charset(bytes).map(str::to_string)),
        "text/html" => with_charset("text/html", html_charset(bytes)),
        "text/xml" => with_charset("text/xml", xml_charset(bytes)),
        other => other.to_string(),
    })
}

/// Mirrors Go's `mimetype/internal/magic.Text` detector: a BOM always counts
/// as text, otherwise the first 4096 bytes must not contain a binary control
/// byte. High bytes and invalid UTF-8 are text as far as this detector is
/// concerned (the charset helper then picks Latin-1/Windows-1252).
fn mimetype_text(bytes: &[u8]) -> bool {
    let prefix = sniff(bytes);
    if bom_charset(prefix).is_some() {
        return true;
    }
    !prefix.iter().any(|byte| {
        *byte <= 0x08
            || *byte == 0x0B
            || (0x0E..=0x1A).contains(byte)
            || (0x1C..=0x1F).contains(byte)
    })
}

/// The `mimetype` text subtree, in the same order as `tree.go`.
///
/// XML/JSON sub-types, Netpbm, RFC 822 and GEDCOM are intentionally absent
/// (see [`detect_content_type`]); their payloads fall back to the parent type.
fn pocketbase_text_subtype(prefix: &[u8]) -> &'static str {
    if is_svg(prefix) {
        return "image/svg+xml";
    }
    if is_html(prefix) {
        return "text/html";
    }
    if is_xml(prefix) {
        if is_xhtml(prefix) {
            return "application/xhtml+xml";
        }
        return "text/xml";
    }
    if is_php_page(prefix) {
        return "text/x-php";
    }
    if let Some(script) = shebang_content_type(prefix) {
        return script;
    }
    if is_json(prefix) {
        return "application/json";
    }
    if is_ndjson(prefix) {
        return "application/x-ndjson";
    }
    if prefix.starts_with(b"{\\rtf") {
        return "text/rtf";
    }
    if is_srt(prefix) {
        return "application/x-subrip";
    }
    if is_csv(prefix, b',') {
        return "text/csv";
    }
    if is_csv(prefix, b'\t') {
        return "text/tab-separated-values";
    }
    if is_vcard(prefix) {
        return "text/vcard";
    }
    if is_icalendar(prefix) {
        return "text/calendar";
    }
    if is_warc(prefix) {
        return "application/warc";
    }
    if is_vtt(prefix) {
        return "text/vtt";
    }
    TEXT_PLAIN
}

/// The signatures `mimetype` checks in `magic.HTML` (compared
/// case-insensitively, followed by whitespace or `>`).
const HTML_SIGNATURES: &[&[u8]] = &[
    b"<!DOCTYPE HTML",
    b"<HTML",
    b"<HEAD",
    b"<SCRIPT",
    b"<IFRAME",
    b"<H1",
    b"<DIV",
    b"<FONT",
    b"<TABLE",
    b"<A",
    b"<STYLE",
    b"<TITLE",
    b"<B",
    b"<BODY",
    b"<BR",
    b"<P",
    b"<!--",
];

/// Ported `magic.HTML` / `magic.markup`.
fn is_html(bytes: &[u8]) -> bool {
    let bytes = trim_start_ws(strip_utf8_bom(bytes));
    HTML_SIGNATURES.iter().any(|signature| {
        ascii_prefix_ci(bytes, signature)
            && bytes.len() > signature.len()
            && (is_ascii_ws(bytes[signature.len()]) || bytes[signature.len()] == b'>')
    })
}

/// Ported `magic.XML`.
fn is_xml(bytes: &[u8]) -> bool {
    let bytes = trim_start_ws(strip_utf8_bom(bytes));
    const SIGNATURE: &[u8] = b"<?XML";
    ascii_prefix_ci(bytes, SIGNATURE)
        && bytes.len() > SIGNATURE.len()
        && (is_ascii_ws(bytes[SIGNATURE.len()]) || bytes[SIGNATURE.len()] == b'>')
}

/// Ported `magic.XHTML` (a child of the `text/xml` node).
fn is_xhtml(bytes: &[u8]) -> bool {
    let window = &bytes[..bytes.len().min(CHARSET_SNIFF_LEN)];
    let lowered = window.to_ascii_lowercase();
    let collapsed = collapse_ascii_ws(&lowered);
    find_subslice(&collapsed, b"<!doctype html").is_some()
        || find_subslice(&collapsed, b"<html xmlns=").is_some()
}

/// Ported `magic.Svg`: either a bare `<svg>` element with the SVG namespace or
/// an XML declaration with a required `version` attribute followed by `<svg>`.
fn is_svg(bytes: &[u8]) -> bool {
    svg_without_xml_declaration(bytes) || svg_with_xml_declaration(bytes)
}

fn svg_without_xml_declaration(bytes: &[u8]) -> bool {
    let mut rest = trim_start_ws(bytes);
    // Go skips leading whitespace and any number of leading HTML comments.
    loop {
        rest = trim_start_ws(rest);
        if let Some(comment) = rest.strip_prefix(b"<!--")
            && let Some(end) = find_subslice(comment, b"-->")
        {
            rest = &comment[end + 3..];
            continue;
        }
        break;
    }
    if !rest.starts_with(b"<svg") {
        return false;
    }
    parse_tag_attributes(rest, b"<svg".len())
        .into_iter()
        .any(|(name, value)| name == b"xmlns" && value == b"http://www.w3.org/2000/svg")
}

fn svg_with_xml_declaration(bytes: &[u8]) -> bool {
    let rest = trim_start_ws(bytes);
    if !rest.starts_with(b"<?xml") {
        return false;
    }
    let attributes = parse_tag_attributes(rest, b"<?xml".len());
    if !attributes.iter().any(|(name, _)| *name == b"version") {
        return false;
    }
    find_subslice(&rest[..rest.len().min(DETECTION_SNIFF_LEN)], b"<svg").is_some()
}

/// Ported `magic.JSON`: a JSON object or array that parses as far as the
/// detection window allows (`mimetype` accepts a clean prefix when the input
/// was truncated at 4096 bytes).
fn is_json(bytes: &[u8]) -> bool {
    let trimmed = trim_start_ws(bytes);
    let Some(&first) = trimmed.first() else {
        return false;
    };
    if first != b'{' && first != b'[' {
        return false;
    }
    match serde_json::from_slice::<serde_json::Value>(trimmed) {
        Ok(_) => true,
        Err(error) => bytes.len() >= DETECTION_SNIFF_LEN && error.is_eof(),
    }
}

/// Ported `magic.NdJSON`: more than one line, every complete line a valid JSON
/// document, and at least one object/array line.
fn is_ndjson(bytes: &[u8]) -> bool {
    let Ok(text) = std::str::from_utf8(bytes) else {
        return false;
    };
    let lines: Vec<&str> = text.lines().collect();
    if lines.len() < 2 {
        return false;
    }
    let truncated = bytes.len() >= DETECTION_SNIFF_LEN;
    let mut objects = 0;
    for (index, line) in lines.iter().enumerate() {
        let line = line.trim_start();
        if line.is_empty() {
            continue;
        }
        let is_last = index + 1 == lines.len();
        match serde_json::from_str::<serde_json::Value>(line) {
            Ok(_) => {
                if line.starts_with('{') || line.starts_with('[') {
                    objects += 1;
                }
            }
            Err(error) => {
                // Only the final line may be cut by the detection window.
                if is_last && truncated && error.is_eof() {
                    continue;
                }
                return false;
            }
        }
    }
    objects > 0
}

/// Ported `magic.CSV`/`magic.TSV` field-count check (without multi-line quoted
/// fields, which `mimetype` supports but which no `/api/files` fixture needs).
fn is_csv(bytes: &[u8], separator: u8) -> bool {
    let Ok(text) = std::str::from_utf8(bytes) else {
        return false;
    };
    let truncated = bytes.len() >= DETECTION_SNIFF_LEN;
    let mut records: Vec<usize> = Vec::new();
    for line in text.lines() {
        let line = line.trim_end_matches('\r');
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        records.push(count_csv_fields(line.as_bytes(), separator));
    }
    if records.len() < 2 || records[0] < 2 {
        return false;
    }
    let header = records[0];
    for (index, &fields) in records.iter().enumerate().skip(1) {
        if fields == header {
            continue;
        }
        // `mimetype` tolerates a short final row only when the input was cut
        // at the read limit.
        if truncated && index + 1 == records.len() && fields < header {
            continue;
        }
        return false;
    }
    true
}

/// Counts comma/tab separated fields on a single CSV line, honouring quotes.
fn count_csv_fields(line: &[u8], separator: u8) -> usize {
    let mut fields = 1;
    let mut index = 0;
    while index < line.len() {
        if line[index] == b'"' {
            index += 1;
            while index < line.len() {
                if line[index] == b'"' {
                    index += 1;
                    if index < line.len() && line[index] == b'"' {
                        index += 1;
                        continue;
                    }
                    break;
                }
                index += 1;
            }
            continue;
        }
        if line[index] == separator {
            fields += 1;
        }
        index += 1;
    }
    fields
}

/// Ported `magic.Srt` (number, timestamp range, non-empty text line).
fn is_srt(bytes: &[u8]) -> bool {
    let Ok(text) = std::str::from_utf8(bytes) else {
        return false;
    };
    let mut lines = text.lines();
    let Some(first) = lines.next() else {
        return false;
    };
    if first != "1" {
        return false;
    }
    let Some(timestamps) = lines.next() else {
        return false;
    };
    if timestamps.len() != 29 || timestamps.contains('.') {
        return false;
    }
    let Some((start, end)) = timestamps.split_once(" --> ") else {
        return false;
    };
    let (Some(start), Some(end)) = (parse_srt_timestamp(start), parse_srt_timestamp(end)) else {
        return false;
    };
    start <= end && lines.next().is_some_and(|line| !line.is_empty())
}

/// Parses an SRT timestamp (`HH:MM:SS,mmm`) into milliseconds.
fn parse_srt_timestamp(value: &str) -> Option<u64> {
    let bytes = value.as_bytes();
    if bytes.len() != 12 || bytes[2] != b':' || bytes[5] != b':' || bytes[8] != b',' {
        return None;
    }
    let digits =
        |range: std::ops::Range<usize>| -> Option<u64> { value.get(range)?.parse::<u64>().ok() };
    let hours = digits(0..2)?;
    let minutes = digits(3..5)?;
    let seconds = digits(6..8)?;
    let millis = digits(9..12)?;
    if minutes > 59 || seconds > 59 {
        return None;
    }
    Some(((hours * 60 + minutes) * 60 + seconds) * 1000 + millis)
}

/// Ported `magic.Vtt` prefix checks.
fn is_vtt(bytes: &[u8]) -> bool {
    const PREFIXES: &[&[u8]] = &[
        b"\xEF\xBB\xBFWEBVTT\n",
        b"\xEF\xBB\xBFWEBVTT\r",
        b"\xEF\xBB\xBFWEBVTT ",
        b"\xEF\xBB\xBFWEBVTT\t",
        b"WEBVTT\n",
        b"WEBVTT\r",
        b"WEBVTT ",
        b"WEBVTT\t",
    ];
    PREFIXES.iter().any(|prefix| bytes.starts_with(prefix))
        || bytes == b"WEBVTT"
        || bytes == b"\xEF\xBB\xBFWEBVTT"
}

/// Ported `magic.VCard` (`ciPrefix`).
fn is_vcard(bytes: &[u8]) -> bool {
    ci_prefix_with_extra(bytes, b"BEGIN:VCARD\n") || ci_prefix_with_extra(bytes, b"BEGIN:VCARD\r\n")
}

/// Ported `magic.ICalendar` (`ciPrefix`).
fn is_icalendar(bytes: &[u8]) -> bool {
    ci_prefix_with_extra(bytes, b"BEGIN:VCALENDAR\n")
        || ci_prefix_with_extra(bytes, b"BEGIN:VCALENDAR\r\n")
}

/// Ported `magic.Warc`.
fn is_warc(bytes: &[u8]) -> bool {
    bytes.starts_with(b"WARC/1.0") || bytes.starts_with(b"WARC/1.1")
}

/// Ported `magic.Php` page form (`<?php` and the short-tag openings).
fn is_php_page(bytes: &[u8]) -> bool {
    ci_prefix_with_extra(bytes, b"<?PHP")
        || bytes.starts_with(b"<?\n")
        || bytes.starts_with(b"<?\r")
        || bytes.starts_with(b"<? ")
}

/// Ported `mimetype` shebang detectors (PHP, JS, Lua, Perl, Python, Ruby, Tcl
/// and shell), collapsed into one lookup because no two interpreters overlap.
fn shebang_content_type(bytes: &[u8]) -> Option<&'static str> {
    let line = bytes.split(|byte| *byte == b'\n').next()?;
    let line = line.strip_suffix(b"\r").unwrap_or(line);
    if !line.starts_with(b"#!") {
        return None;
    }
    // `mimetype`'s CompactWS flag lets `env  -S  interpreter` use any run of
    // whitespace; collapsing it makes the signature table flat.
    let line = collapse_ascii_ws(trim_start_ws(&line[2..]));
    let signatures: &[(&[u8], bool, &str)] = &[
        (b"/usr/local/bin/php", false, "text/x-php"),
        (b"/usr/bin/php", false, "text/x-php"),
        (b"/usr/bin/env php", true, "text/x-php"),
        (b"/usr/bin/env -S php", true, "text/x-php"),
        (b"/bin/node", false, "text/javascript"),
        (b"/usr/bin/node", false, "text/javascript"),
        (b"/bin/nodejs", false, "text/javascript"),
        (b"/usr/bin/nodejs", false, "text/javascript"),
        (b"/usr/bin/env node", true, "text/javascript"),
        (b"/usr/bin/env -S node", true, "text/javascript"),
        (b"/usr/bin/env nodejs", true, "text/javascript"),
        (b"/usr/bin/env -S nodejs", true, "text/javascript"),
        (b"/usr/bin/lua", true, "text/x-lua"),
        (b"/usr/local/bin/lua", true, "text/x-lua"),
        (b"/usr/bin/env lua", true, "text/x-lua"),
        (b"/usr/bin/env -S lua", true, "text/x-lua"),
        (b"/usr/bin/perl", true, "text/x-perl"),
        (b"/usr/bin/env perl", true, "text/x-perl"),
        (b"/usr/bin/env -S perl", true, "text/x-perl"),
        (b"/usr/bin/python", false, "text/x-python"),
        (b"/usr/local/bin/python", false, "text/x-python"),
        (b"/usr/bin/env python", true, "text/x-python"),
        (b"/usr/bin/env -S python", true, "text/x-python"),
        (b"/usr/bin/python2", false, "text/x-python"),
        (b"/usr/local/bin/python2", false, "text/x-python"),
        (b"/usr/bin/env python2", true, "text/x-python"),
        (b"/usr/bin/env -S python2", true, "text/x-python"),
        (b"/usr/bin/python3", false, "text/x-python"),
        (b"/usr/local/bin/python3", false, "text/x-python"),
        (b"/usr/bin/env python3", true, "text/x-python"),
        (b"/usr/bin/env -S python3", true, "text/x-python"),
        (b"/usr/bin/ruby", false, "text/x-ruby"),
        (b"/usr/local/bin/ruby", false, "text/x-ruby"),
        (b"/usr/bin/env ruby", true, "text/x-ruby"),
        (b"/usr/bin/env -S ruby", true, "text/x-ruby"),
        (b"/usr/bin/tcl", false, "text/x-tcl"),
        (b"/usr/local/bin/tcl", false, "text/x-tcl"),
        (b"/usr/bin/env tcl", true, "text/x-tcl"),
        (b"/usr/bin/env -S tcl", true, "text/x-tcl"),
        (b"/usr/bin/tclsh", false, "text/x-tcl"),
        (b"/usr/local/bin/tclsh", false, "text/x-tcl"),
        (b"/usr/bin/env tclsh", true, "text/x-tcl"),
        (b"/usr/bin/env -S tclsh", true, "text/x-tcl"),
        (b"/usr/bin/wish", false, "text/x-tcl"),
        (b"/usr/local/bin/wish", false, "text/x-tcl"),
        (b"/usr/bin/env wish", true, "text/x-tcl"),
        (b"/usr/bin/env -S wish", true, "text/x-tcl"),
        (b"/bin/sh", true, "text/x-shellscript"),
        (b"/bin/bash", true, "text/x-shellscript"),
        (b"/usr/local/bin/bash", true, "text/x-shellscript"),
        (b"/usr/bin/env bash", true, "text/x-shellscript"),
        (b"/usr/bin/env -S bash", true, "text/x-shellscript"),
        (b"/bin/csh", true, "text/x-shellscript"),
        (b"/usr/local/bin/csh", true, "text/x-shellscript"),
        (b"/usr/bin/env csh", true, "text/x-shellscript"),
        (b"/usr/bin/env -S csh", true, "text/x-shellscript"),
        (b"/bin/dash", true, "text/x-shellscript"),
        (b"/usr/local/bin/dash", true, "text/x-shellscript"),
        (b"/usr/bin/env dash", true, "text/x-shellscript"),
        (b"/usr/bin/env -S dash", true, "text/x-shellscript"),
        (b"/bin/ksh", true, "text/x-shellscript"),
        (b"/usr/local/bin/ksh", true, "text/x-shellscript"),
        (b"/usr/bin/env ksh", true, "text/x-shellscript"),
        (b"/usr/bin/env -S ksh", true, "text/x-shellscript"),
        (b"/bin/tcsh", true, "text/x-shellscript"),
        (b"/usr/local/bin/tcsh", true, "text/x-shellscript"),
        (b"/usr/bin/env tcsh", true, "text/x-shellscript"),
        (b"/usr/bin/env -S tcsh", true, "text/x-shellscript"),
        (b"/bin/zsh", true, "text/x-shellscript"),
        (b"/usr/local/bin/zsh", true, "text/x-shellscript"),
        (b"/usr/bin/env zsh", true, "text/x-shellscript"),
        (b"/usr/bin/env -S zsh", true, "text/x-shellscript"),
    ];
    signatures.iter().find_map(|(signature, full_word, mime)| {
        if !line.starts_with(signature) {
            return None;
        }
        if *full_word && line.len() > signature.len() && line[signature.len()] != b' ' {
            return None;
        }
        Some(*mime)
    })
}

/// Appends a `charset` parameter when one was detected.
fn with_charset(mime: &str, charset: Option<String>) -> String {
    match charset {
        Some(charset) => format!("{mime}; charset={charset}"),
        None => mime.to_string(),
    }
}

/// Mirrors Go's `charset.FromHTML`: BOM first, then a `<meta>` charset, then
/// the plain-text charset.
fn html_charset(bytes: &[u8]) -> Option<String> {
    let window = &bytes[..bytes.len().min(CHARSET_SNIFF_LEN)];
    if let Some(charset) = bom_charset(window) {
        return Some(charset.to_string());
    }
    if let Some(charset) = html_meta_charset(window) {
        return Some(charset);
    }
    plain_charset(bytes).map(str::to_string)
}

/// Mirrors Go's `charset.FromXML`: the `encoding` attribute of the XML
/// declaration, then the plain-text charset.
fn xml_charset(bytes: &[u8]) -> Option<String> {
    let window = &bytes[..bytes.len().min(CHARSET_SNIFF_LEN)];
    if let Some(charset) = xml_declared_charset(window) {
        return Some(charset);
    }
    plain_charset(bytes).map(str::to_string)
}

fn xml_declared_charset(window: &[u8]) -> Option<String> {
    let mut search = 0;
    while let Some(relative) = find_subslice(&window[search..], b"<?xml") {
        let start = search + relative + b"<?xml".len();
        for (name, value) in parse_tag_attributes(window, start) {
            if name == b"encoding" && !value.is_empty() {
                return Some(String::from_utf8_lossy(value).into_owned());
            }
        }
        search = start;
    }
    None
}

fn html_meta_charset(window: &[u8]) -> Option<String> {
    let lowered = window.to_ascii_lowercase();
    let body = find_subslice(&lowered, b"<body").unwrap_or(lowered.len());
    let mut search = 0;
    while let Some(relative) = find_subslice(&lowered[search..body], b"<meta") {
        let start = search + relative + b"<meta".len();
        if start >= window.len() {
            return None;
        }
        let next = window[start];
        if !is_ascii_ws(next) && next != b'/' {
            return None;
        }
        let mut pragma = false;
        let mut charset: Option<String> = None;
        let mut needs_pragma: Option<bool> = None;
        for (name, value) in parse_tag_attributes(window, start) {
            match name.to_ascii_lowercase().as_slice() {
                b"http-equiv" if value.eq_ignore_ascii_case(b"content-type") => pragma = true,
                b"content" => {
                    if let Some(found) = charset_from_meta_content(value) {
                        charset = Some(found);
                        needs_pragma = Some(true);
                    }
                }
                b"charset" => {
                    charset = Some(String::from_utf8_lossy(value).into_owned());
                    needs_pragma = Some(false);
                }
                _ => {}
            }
        }
        match needs_pragma {
            Some(false) => return charset,
            Some(true) if pragma => return charset,
            _ => {}
        }
        search = start;
    }
    None
}

/// Extracts the `charset=` token from a `<meta content="...">` value.
fn charset_from_meta_content(value: &[u8]) -> Option<String> {
    let mut search = 0;
    while let Some(relative) = find_subslice(&value[search..], b"charset") {
        let mut index = search + relative + b"charset".len();
        while index < value.len() && is_ascii_ws(value[index]) {
            index += 1;
        }
        if index >= value.len() || value[index] != b'=' {
            search = index;
            continue;
        }
        index += 1;
        while index < value.len() && is_ascii_ws(value[index]) {
            index += 1;
        }
        if index >= value.len() {
            return None;
        }
        let quote = value[index];
        if quote == b'"' || quote == b'\'' {
            index += 1;
            let start = index;
            while index < value.len() && value[index] != quote {
                index += 1;
            }
            return Some(String::from_utf8_lossy(&value[start..index]).into_owned());
        }
        let start = index;
        while index < value.len()
            && !matches!(value[index], b';' | b'\t' | b'\n' | 0x0c | b'\r' | b' ')
        {
            index += 1;
        }
        return Some(String::from_utf8_lossy(&value[start..index]).into_owned());
    }
    None
}

/// Parses the attributes of an SGML tag starting at `start` (after the tag
/// name). Returns `(name, value)` pairs; a value-less attribute yields an empty
/// value. Mirrors `mimetype/internal/markup.GetAnAttribute` closely enough for
/// the SVG/HTML/XML charset checks.
fn parse_tag_attributes(bytes: &[u8], start: usize) -> Vec<(&[u8], &[u8])> {
    let mut attributes = Vec::new();
    let mut position = start;
    loop {
        while position < bytes.len() && (is_ascii_ws(bytes[position]) || bytes[position] == b'/') {
            position += 1;
        }
        if position >= bytes.len() || bytes[position] == b'>' {
            break;
        }
        let name_start = position;
        while position < bytes.len()
            && !is_ascii_ws(bytes[position])
            && !matches!(bytes[position], b'=' | b'>' | b'/')
        {
            position += 1;
        }
        let name = &bytes[name_start..position];
        while position < bytes.len() && is_ascii_ws(bytes[position]) {
            position += 1;
        }
        if position >= bytes.len() || bytes[position] != b'=' {
            if !name.is_empty() {
                attributes.push((name, &b""[..]));
            }
            if position < bytes.len() && !is_ascii_ws(bytes[position]) {
                position += 1;
            }
            continue;
        }
        position += 1;
        while position < bytes.len() && is_ascii_ws(bytes[position]) {
            position += 1;
        }
        let value = if position < bytes.len() && matches!(bytes[position], b'"' | b'\'') {
            let quote = bytes[position];
            position += 1;
            let value_start = position;
            while position < bytes.len() && bytes[position] != quote {
                position += 1;
            }
            let value = &bytes[value_start..position];
            if position < bytes.len() {
                position += 1;
            }
            value
        } else {
            let value_start = position;
            while position < bytes.len() && !is_ascii_ws(bytes[position]) && bytes[position] != b'>'
            {
                position += 1;
            }
            &bytes[value_start..position]
        };
        if !name.is_empty() {
            attributes.push((name, value));
        }
    }
    attributes
}

fn is_ascii_ws(byte: u8) -> bool {
    matches!(byte, b'\t' | b'\n' | 0x0c | b'\r' | b' ')
}

fn trim_start_ws(mut bytes: &[u8]) -> &[u8] {
    while let Some((&first, rest)) = bytes.split_first() {
        if is_ascii_ws(first) {
            bytes = rest;
        } else {
            break;
        }
    }
    bytes
}

fn strip_utf8_bom(bytes: &[u8]) -> &[u8] {
    bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(bytes)
}

fn ascii_prefix_ci(bytes: &[u8], signature: &[u8]) -> bool {
    bytes.len() >= signature.len() && bytes[..signature.len()].eq_ignore_ascii_case(signature)
}

/// `mimetype`'s `ciPrefix` requires at least one byte after the signature.
fn ci_prefix_with_extra(bytes: &[u8], signature: &[u8]) -> bool {
    bytes.len() > signature.len() && bytes[..signature.len()].eq_ignore_ascii_case(signature)
}

fn collapse_ascii_ws(bytes: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(bytes.len());
    let mut in_whitespace = false;
    for &byte in bytes {
        if is_ascii_ws(byte) {
            if !in_whitespace {
                out.push(b' ');
                in_whitespace = true;
            }
        } else {
            out.push(byte);
            in_whitespace = false;
        }
    }
    out
}

/// Mirrors Go's `charset.FromPlain`: BOM first, then valid UTF-8, then the
/// Latin-1/Windows-1252 fallback.
fn plain_charset(bytes: &[u8]) -> Option<&'static str> {
    let prefix = &bytes[..bytes.len().min(CHARSET_SNIFF_LEN)];
    if prefix.is_empty() {
        return None;
    }
    if let Some(charset) = bom_charset(prefix) {
        return Some(charset);
    }

    // Eliminate a partial UTF-8 rune at the sniff boundary (Go drops at most
    // the last three continuation bytes).
    let mut content = prefix;
    for index in (prefix.len().saturating_sub(3)..prefix.len()).rev() {
        let byte = prefix[index];
        if byte < 0x80 {
            break;
        }
        if byte & 0xC0 != 0x80 {
            content = &prefix[..index];
            break;
        }
    }
    if std::str::from_utf8(content).is_ok() {
        return Some("utf-8");
    }

    latin_charset(prefix)
}

/// Mirrors Go's `charset.latin`: ISO-8859-1 when every byte is valid Latin-1
/// text, Windows-1252 when a C1 control byte is present, and no charset when
/// the payload contains a byte that is not text in either encoding.
fn latin_charset(bytes: &[u8]) -> Option<&'static str> {
    let mut has_c1_control = false;
    for byte in bytes {
        let allowed = matches!(
            byte,
            0x07..=0x0D | 0x1B | 0x20..=0x7E | 0x85 | 0xA0..=0xFF
        );
        if !allowed {
            return None;
        }
        if (0x80..=0x9F).contains(byte) {
            has_c1_control = true;
        }
    }
    Some(if has_c1_control {
        "windows-1252"
    } else {
        "iso-8859-1"
    })
}

/// Returns the charset declared by a byte-order mark, if any.
fn bom_charset(bytes: &[u8]) -> Option<&'static str> {
    const BOMS: [(&[u8], &str); 5] = [
        (&[0xEF, 0xBB, 0xBF], "utf-8"),
        (&[0x00, 0x00, 0xFE, 0xFF], "utf-32be"),
        (&[0xFF, 0xFE, 0x00, 0x00], "utf-32le"),
        (&[0xFE, 0xFF], "utf-16be"),
        (&[0xFF, 0xFE], "utf-16le"),
    ];
    BOMS.iter()
        .find(|(bom, _)| bytes.starts_with(bom))
        .map(|(_, charset)| *charset)
}

/// Returns the lowercase extension of `file_key` including the dot, matching
/// Go's `filepath.Ext`.
fn extension_of(file_key: &str) -> Option<String> {
    let name = Path::new(file_key).file_name()?.to_string_lossy();
    let (_, extension) = name.rsplit_once('.')?;
    Some(format!(".{}", extension.to_ascii_lowercase()))
}

#[cfg(test)]
mod tests {
    use super::*;

    const PNG_1X1: &[u8] = &[
        0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x48, 0x44,
        0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1f,
        0x15, 0xc4, 0x89, 0x00, 0x00, 0x00, 0x0a, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9c, 0x63, 0x00,
        0x01, 0x00, 0x00, 0x05, 0x00, 0x01, 0x0d, 0x0a, 0x2d, 0xb4, 0x00, 0x00, 0x00, 0x00, 0x49,
        0x45, 0x4e, 0x44, 0xae, 0x42, 0x60, 0x82,
    ];

    /// A minimal 1x1 JPEG (159 bytes).
    const JPEG_1X1: &[u8] = &[
        0xff, 0xd8, 0xff, 0xe0, 0x00, 0x10, 0x4a, 0x46, 0x49, 0x46, 0x00, 0x01, 0x01, 0x00, 0x00,
        0x01, 0x00, 0x01, 0x00, 0x00, 0xff, 0xdb, 0x00, 0x43, 0x00, 0x08, 0x06, 0x06, 0x07, 0x06,
        0x05, 0x08, 0x07, 0x07, 0x07, 0x09, 0x09, 0x08, 0x0a, 0x0c, 0x14, 0x0d, 0x0c, 0x0b, 0x0b,
        0x0c, 0x19, 0x12, 0x13, 0x0f, 0x14, 0x1d, 0x1a, 0x1f, 0x1e, 0x1d, 0x1a, 0x1c, 0x1c, 0x20,
        0x24, 0x2e, 0x27, 0x20, 0x22, 0x2c, 0x23, 0x1c, 0x1c, 0x28, 0x37, 0x29, 0x2c, 0x30, 0x31,
        0x34, 0x34, 0x34, 0x1f, 0x27, 0x39, 0x3d, 0x38, 0x32, 0x3c, 0x2e, 0x33, 0x34, 0x32, 0xff,
        0xc0, 0x00, 0x0b, 0x08, 0x00, 0x01, 0x00, 0x01, 0x01, 0x01, 0x11, 0x00, 0xff, 0xc4, 0x00,
        0x14, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x0b, 0xff, 0xc4, 0x00, 0x14, 0x10, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0xff, 0xda, 0x00, 0x08,
        0x01, 0x01, 0x00, 0x00, 0x3f, 0x00, 0x1f, 0xff, 0xd9,
    ];

    /// Builds one ZIP local-file-header entry the way `mimetype`'s
    /// `zipIterator` reads it (name length at offset 26, name at offset 30).
    fn zip_entry(name: &str, compression: u8) -> Vec<u8> {
        let name = name.as_bytes();
        let mut entry = Vec::with_capacity(30 + name.len());
        entry.extend_from_slice(b"PK\x03\x04");
        let mut header = [0u8; 22];
        header[4] = compression; // compression method at the absolute offset 8
        header[10] = 1; // non-zero CRC so the Zipflinger quirk does not apply
        entry.extend_from_slice(&header);
        entry.extend_from_slice(&u16::try_from(name.len()).unwrap().to_le_bytes());
        entry.extend_from_slice(&0u16.to_le_bytes());
        entry.extend_from_slice(name);
        entry
    }

    fn zip_archive(entries: &[&str]) -> Vec<u8> {
        let mut bytes = Vec::new();
        for entry in entries {
            bytes.extend_from_slice(&zip_entry(entry, 8));
        }
        bytes
    }

    /// An OpenDocument/EPUB ZIP: the uncompressed `mimetype` entry is the
    /// first one, so the MIME string starts at detection offset 30.
    fn open_document_zip(mime: &str) -> Vec<u8> {
        let mut bytes = zip_entry("mimetype", 0);
        bytes.extend_from_slice(mime.as_bytes());
        bytes
    }

    /// A minimal Matroska/WebM header (> 256 bytes so `infer` also matches).
    fn matroska(doc_type: &str) -> Vec<u8> {
        let mut bytes = vec![
            0x1A,
            0x45,
            0xDF,
            0xA3,
            0x42,
            0x82,
            0x80 | doc_type.len() as u8,
        ];
        bytes.extend_from_slice(doc_type.as_bytes());
        bytes.resize(300, 0);
        bytes
    }

    fn gif() -> Vec<u8> {
        let mut bytes = b"GIF89a\x01\x00\x01\x00\x80\x00\x00".to_vec();
        bytes.resize(64, 0);
        bytes
    }

    fn webp() -> Vec<u8> {
        let mut bytes = b"RIFF\x24\x00\x00\x00WEBPVP8 ".to_vec();
        bytes.resize(64, 0);
        bytes
    }

    fn wav() -> Vec<u8> {
        let mut bytes = b"RIFF\x24\x00\x00\x00WAVEfmt ".to_vec();
        bytes.resize(64, 0);
        bytes
    }

    fn aiff() -> Vec<u8> {
        let mut bytes = b"FORM\x00\x00\x00\x00AIFF".to_vec();
        bytes.resize(64, 0);
        bytes
    }

    fn flac() -> Vec<u8> {
        let mut bytes = b"fLaC\x00\x00\x00\x22".to_vec();
        bytes.resize(64, 0);
        bytes
    }

    fn ape() -> Vec<u8> {
        let mut bytes = b"MAC \x96\x0F\x00\x00\x34\x00\x00\x00\x18\x00\x00\x00\x90\xE3".to_vec();
        bytes.resize(64, 0);
        bytes
    }

    fn m4a() -> Vec<u8> {
        let mut bytes = b"\x00\x00\x00\x20ftypM4A ".to_vec();
        bytes.resize(64, 0);
        bytes
    }

    fn mp4() -> Vec<u8> {
        let mut bytes = b"\x00\x00\x00\x18ftypmp42".to_vec();
        bytes.resize(64, 0);
        bytes
    }

    fn avi() -> Vec<u8> {
        let mut bytes = b"RIFF\x24\x00\x00\x00AVI LIST".to_vec();
        bytes.resize(64, 0);
        bytes
    }

    fn ogg(codec: &[u8]) -> Vec<u8> {
        let mut bytes = b"OggS\x00".to_vec();
        bytes.resize(28, 0);
        bytes.extend_from_slice(codec);
        // `mimetype` only inspects the codec header when at least 37 bytes
        // are available.
        bytes.resize(bytes.len().max(40), 0);
        bytes
    }

    fn apng() -> Vec<u8> {
        let mut bytes = PNG_SIGNATURE.to_vec();
        bytes.extend_from_slice(&[0, 0, 0, 8]);
        bytes.extend_from_slice(b"acTL");
        bytes.extend_from_slice(&[0, 0, 0, 1, 0, 0, 0, 1, 0, 0, 0, 0]);
        bytes.extend_from_slice(&[0, 0, 0, 1]);
        bytes.extend_from_slice(b"IDAT");
        bytes.extend_from_slice(&[0; 8]);
        bytes
    }

    fn eot() -> Vec<u8> {
        let mut bytes = vec![0u8; 64];
        bytes[8..11].copy_from_slice(&[0x02, 0x00, 0x01]);
        bytes[34..36].copy_from_slice(b"LP");
        bytes
    }

    fn woff(flavor: &[u8]) -> Vec<u8> {
        let mut bytes = b"wOFF".to_vec();
        bytes.extend_from_slice(flavor);
        bytes.resize(64, 0);
        bytes
    }

    fn woff2() -> Vec<u8> {
        let mut bytes = b"wOF2".to_vec();
        bytes.extend_from_slice(&[0x00, 0x01, 0x00, 0x00]);
        bytes.resize(64, 0);
        bytes
    }

    fn ttf() -> Vec<u8> {
        let mut bytes = vec![0u8; 200];
        bytes[..4].copy_from_slice(&[0x00, 0x01, 0x00, 0x00]);
        bytes[12..16].copy_from_slice(b"cmap");
        bytes
    }

    fn otf() -> Vec<u8> {
        let mut bytes = b"OTTO".to_vec();
        bytes.extend_from_slice(&[0u8; 60]);
        bytes[12..16].copy_from_slice(b"CFF ");
        bytes
    }

    fn ttc() -> Vec<u8> {
        let mut bytes = b"ttcf\x00\x01\x00\x00".to_vec();
        bytes.resize(64, 0);
        bytes
    }

    fn mp3() -> Vec<u8> {
        let mut bytes = b"ID3\x03\x00\x00\x00\x00\x00\x10".to_vec();
        bytes.resize(64, 0);
        bytes
    }

    #[test]
    fn detects_common_types_from_magic_bytes() {
        assert_eq!(detect_content_type(PNG_1X1), "image/png");
        assert_eq!(detect_content_type(b"%PDF-1.7\n..."), "application/pdf");
        assert_eq!(
            detect_content_type(b"hello world"),
            "text/plain; charset=utf-8"
        );
        assert_eq!(
            detect_content_type(&[0x00, 0x01, 0x02, 0xff]),
            "application/octet-stream"
        );
        assert_eq!(
            detect_content_type(b"<!DOCTYPE html><p>x</p>"),
            "text/html; charset=utf-8"
        );
        assert_eq!(detect_content_type(br#"{"a":1}"#), "application/json");
    }

    /// Matrix captured from the Go oracle (`mimetype` v1.4.16 through
    /// PocketBase's `filesystem.Upload`): the text detector accepts high
    /// bytes, invalid UTF-8 becomes Latin-1/Windows-1252, and only "binary"
    /// control bytes fall back to `application/octet-stream`.
    #[test]
    fn detects_go_mimetype_text_charset_matrix() {
        let cases: &[(&[u8], &str)] = &[
            // Empty input falls back to plain text without a charset.
            (b"", "text/plain"),
            (b"hello world\n", "text/plain; charset=utf-8"),
            ("héllo".as_bytes(), "text/plain; charset=utf-8"),
            // 0xAB is a valid ISO-8859-1 letter but not valid UTF-8.
            (&[0xAB; 64], "text/plain; charset=iso-8859-1"),
            (&[0xA0, 0xE9, 0xFF], "text/plain; charset=iso-8859-1"),
            // C1 control bytes make Go choose Windows-1252 ...
            (&[0x85, b'a'], "text/plain; charset=windows-1252"),
            // 0x80 is a non-ISO extended-ASCII byte (Mac/IBM), which Go's
            // Latin-1 charset helper rejects, so no charset is emitted.
            (&[0x80], "text/plain"),
            // 0x7F is valid ASCII, so Go reports UTF-8 even though it is
            // absent from the Latin-1 charset table.
            (&[0x7F], "text/plain; charset=utf-8"),
            // BOMs are honoured before the plain-text check.
            (&[0xEF, 0xBB, 0xBF, b'h', b'i'], "text/plain; charset=utf-8"),
            (&[0xFF, 0xFE, b'a', 0x00], "text/plain; charset=utf-16le"),
            (&[0xFE, 0xFF, 0x00, b'a'], "text/plain; charset=utf-16be"),
            // ESC (0x1B) is text for Go's detector, 0x0B is binary.
            (&[0x1B], "text/plain; charset=utf-8"),
            (&[0x0B], "application/octet-stream"),
            (&[0x0E], "application/octet-stream"),
            (&[0x00], "application/octet-stream"),
            // Text detection continues after a 4096-byte clean prefix.
            (&[b'a'; 4096], "text/plain; charset=utf-8"),
        ];
        for (input, expected) in cases {
            assert_eq!(
                detect_content_type(input),
                *expected,
                "input {:?}",
                &input[..input.len().min(16)]
            );
        }

        // A .txt upload of non-UTF-8 text keeps the detected charset instead
        // of the old unconditional `charset=utf-8`.
        assert_eq!(
            detect_content_type_with_name(&[0xAB; 64], "blob_ab12cd34ef.txt"),
            "text/plain; charset=iso-8859-1"
        );
        // The binary detector still wins over a textual extension.
        assert_eq!(
            detect_content_type_with_name(&[0x00, 0xFF, 0x01, 0x02], "fake_ab12cd34ef.txt"),
            "application/octet-stream"
        );
    }

    fn padded(prefix: &[u8], length: usize) -> Vec<u8> {
        let mut bytes = prefix.to_vec();
        bytes.resize(length, 0);
        bytes
    }

    /// Fixture matrix captured from the Go oracle (`mimetype` v1.4.16, the
    /// library PocketBase v0.42.3 stores `Content-Type` from) for the formats
    /// the ticket calls out plus the aliases where `infer` disagrees with
    /// `mimetype`.
    #[test]
    fn detects_pocketbase_fixture_matrix() {
        let cases: Vec<(&str, Vec<u8>, &str)> = vec![
            ("png", PNG_1X1.to_vec(), "image/png"),
            ("jpeg", JPEG_1X1.to_vec(), "image/jpeg"),
            ("gif", gif(), "image/gif"),
            ("webp", webp(), "image/webp"),
            (
                "pdf",
                b"%PDF-1.7\n%\xe2\xe3\xcf\xd3\n1 0 obj\n<<>>\nendobj\n".to_vec(),
                "application/pdf",
            ),
            ("zip", zip_archive(&["hello.txt"]), "application/zip"),
            (
                "text",
                b"hello world\n".to_vec(),
                "text/plain; charset=utf-8",
            ),
            ("json", br#"{"a":1}"#.to_vec(), "application/json"),
            (
                "unknown binary",
                vec![0x00, 0x01, 0x02, 0xFF],
                "application/octet-stream",
            ),
        ];
        for (label, bytes, expected) in cases {
            assert_eq!(detect_content_type(&bytes), expected, "fixture {label}");
        }
    }

    /// ZIP-backed document types are recognized from the archive entries, not
    /// from the upload filename (PocketBase never looks at the name).
    #[test]
    fn detects_zip_documents_from_content_only() {
        let docx = "application/vnd.openxmlformats-officedocument.wordprocessingml.document";
        let xlsx = "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet";
        let pptx = "application/vnd.openxmlformats-officedocument.presentationml.presentation";
        let cases: Vec<(&str, Vec<u8>, &str)> = vec![
            (
                "docx",
                zip_archive(&["[Content_Types].xml", "_rels/.rels", "word/document.xml"]),
                docx,
            ),
            (
                "docx after docProps",
                zip_archive(&["docProps/app.xml", "word/document.xml"]),
                docx,
            ),
            (
                "xlsx",
                zip_archive(&["[Content_Types].xml", "xl/workbook.xml"]),
                xlsx,
            ),
            (
                "pptx",
                zip_archive(&["[Content_Types].xml", "ppt/presentation.xml"]),
                pptx,
            ),
            (
                "odt",
                open_document_zip("application/vnd.oasis.opendocument.text"),
                "application/vnd.oasis.opendocument.text",
            ),
            (
                "ott",
                open_document_zip("application/vnd.oasis.opendocument.text-template"),
                "application/vnd.oasis.opendocument.text-template",
            ),
            (
                "ods",
                open_document_zip("application/vnd.oasis.opendocument.spreadsheet"),
                "application/vnd.oasis.opendocument.spreadsheet",
            ),
            (
                "odp",
                open_document_zip("application/vnd.oasis.opendocument.presentation"),
                "application/vnd.oasis.opendocument.presentation",
            ),
            (
                "epub",
                open_document_zip("application/epub+zip"),
                "application/epub+zip",
            ),
            (
                "jar",
                zip_archive(&["META-INF/", "META-INF/MANIFEST.MF"]),
                "application/java-archive",
            ),
            (
                "apk",
                zip_archive(&["AndroidManifest.xml", "classes.dex"]),
                "application/vnd.android.package-archive",
            ),
            (
                "kmz",
                zip_archive(&["doc.kml"]),
                "application/vnd.google-earth.kmz",
            ),
        ];
        for (label, bytes, expected) in cases {
            assert_eq!(detect_content_type(&bytes), expected, "fixture {label}");
        }

        // A real docx upload keeps its content type even under a `.zip` name,
        // and an ordinary ZIP named `.docx` stays a ZIP: the extension is not
        // part of PocketBase's stored MIME decision.
        let docx = zip_archive(&["[Content_Types].xml", "word/document.xml"]);
        assert_eq!(
            detect_content_type_with_name(&docx, "report_ab12cd34ef.zip"),
            "application/vnd.openxmlformats-officedocument.wordprocessingml.document"
        );
        let zip = zip_archive(&["hello.txt"]);
        assert_eq!(
            detect_content_type_with_name(&zip, "report_ab12cd34ef.docx"),
            "application/zip"
        );

        // Go's Zipflinger special case: an "empty" local header is an APK, even
        // when the filename says `.zip`.
        let zipflinger = padded(b"PK\x03\x04", 44);
        assert_eq!(
            detect_content_type_with_name(&zipflinger, "fake_ab12cd34ef.zip"),
            "application/vnd.android.package-archive"
        );
    }

    /// The ported `mimetype` text subtree (types and charset parameters).
    #[test]
    fn detects_pocketbase_text_types_and_charsets() {
        let cases: Vec<(&str, Vec<u8>, &str)> = vec![
            (
                "svg",
                br#"<svg xmlns="http://www.w3.org/2000/svg"></svg>"#.to_vec(),
                "image/svg+xml",
            ),
            (
                "svg with xml declaration",
                br#"<?xml version="1.0"?><svg xmlns="http://www.w3.org/2000/svg"></svg>"#.to_vec(),
                "image/svg+xml",
            ),
            (
                "svg without namespace",
                br#"<svg width="1"></svg>"#.to_vec(),
                "text/plain; charset=utf-8",
            ),
            (
                "html doctype",
                b"<!DOCTYPE html><p>x</p>".to_vec(),
                "text/html; charset=utf-8",
            ),
            (
                "html div",
                b"<div class=\"x\">hi</div>".to_vec(),
                "text/html; charset=utf-8",
            ),
            (
                "html meta charset",
                b"<!DOCTYPE html><html><head><meta charset=\"iso-8859-1\"></head><body>x</body></html>"
                    .to_vec(),
                "text/html; charset=iso-8859-1",
            ),
            (
                "xml declaration charset",
                br#"<?xml version="1.0" encoding="ISO-8859-1"?><root/>"#.to_vec(),
                "text/xml; charset=ISO-8859-1",
            ),
            (
                "xml without encoding",
                br#"<?xml version="1.0"?><root/>"#.to_vec(),
                "text/xml; charset=utf-8",
            ),
            (
                "xhtml",
                br#"<?xml version="1.0"?><!DOCTYPE html><html xmlns="http://www.w3.org/1999/xhtml"></html>"#
                    .to_vec(),
                "application/xhtml+xml",
            ),
            ("csv", b"a,b,c\n1,2,3\n4,5,6\n".to_vec(), "text/csv"),
            ("tsv", b"a\tb\n1\t2\n".to_vec(), "text/tab-separated-values"),
            ("rtf", b"{\\rtf1\\ansi hello}".to_vec(), "text/rtf"),
            ("vtt", b"WEBVTT\n\n00:00.000 --> 00:01.000\nhi\n".to_vec(), "text/vtt"),
            (
                "vcard",
                b"BEGIN:VCARD\nVERSION:3.0\nEND:VCARD\n".to_vec(),
                "text/vcard",
            ),
            (
                "icalendar",
                b"BEGIN:VCALENDAR\nVERSION:2.0\nEND:VCALENDAR\n".to_vec(),
                "text/calendar",
            ),
            (
                "srt",
                b"1\n00:02:16,612 --> 00:02:19,376\nhello\n".to_vec(),
                "application/x-subrip",
            ),
            (
                "ndjson",
                b"{\"a\":1}\n{\"b\":2}\n".to_vec(),
                "application/x-ndjson",
            ),
            (
                "shell script",
                b"#!/usr/bin/env bash\necho hi\n".to_vec(),
                "text/x-shellscript",
            ),
            (
                "python3 script",
                b"#!/usr/bin/env python3\nprint(1)\n".to_vec(),
                "text/x-python",
            ),
            (
                "node script",
                b"#!/usr/bin/env node\nconsole.log(1)\n".to_vec(),
                "text/javascript",
            ),
            (
                "php page",
                b"<?php echo 'hi'; ?>".to_vec(),
                "text/x-php",
            ),
            (
                "css is plain text (PocketBase recovers text/css only when serving)",
                b"body { color: red }".to_vec(),
                "text/plain; charset=utf-8",
            ),
        ];
        for (label, bytes, expected) in cases {
            assert_eq!(detect_content_type(&bytes), expected, "fixture {label}");
        }
    }

    /// Media/archive aliases where `infer` and `mimetype` spell the same
    /// format differently, plus the signature checks Ferrobase ports itself.
    #[test]
    fn detects_pocketbase_media_and_archive_types() {
        let cases: Vec<(&str, Vec<u8>, &str)> = vec![
            ("ico", padded(&[0x00, 0x00, 0x01, 0x00], 64), "image/x-icon"),
            ("wav", wav(), "audio/wav"),
            ("aiff", aiff(), "audio/aiff"),
            ("flac", flac(), "audio/flac"),
            ("ape", ape(), "audio/ape"),
            ("m4a", m4a(), "audio/x-m4a"),
            ("mp3", mp3(), "audio/mpeg"),
            ("mp4", mp4(), "video/mp4"),
            ("mkv", matroska("matroska"), "video/matroska"),
            ("webm", matroska("webm"), "video/webm"),
            ("avi", avi(), "video/x-msvideo"),
            ("ogg opus", ogg(b"OpusHead"), "audio/ogg"),
            ("ogg theora", ogg(b"\x80theora"), "video/ogg"),
            ("ogg container", ogg(b""), "application/ogg"),
            ("apng", apng(), "image/apng"),
            ("eot", eot(), "application/vnd.ms-fontobject"),
            ("woff", woff(&[0x00, 0x01, 0x00, 0x00]), "font/woff"),
            ("woff2", woff2(), "font/woff2"),
            ("ttf", ttf(), "font/ttf"),
            ("otf", otf(), "font/otf"),
            ("ttc", ttc(), "font/collection"),
            ("bmp", padded(b"BM", 64), "image/bmp"),
            ("tiff", padded(&[0x49, 0x49, 0x2A, 0x00], 64), "image/tiff"),
            (
                "sqlite",
                padded(b"SQLite format 3\x00", 64),
                "application/vnd.sqlite3",
            ),
            (
                "wasm",
                padded(&[0x00, 0x61, 0x73, 0x6D, 0x01, 0x00, 0x00, 0x00], 64),
                "application/wasm",
            ),
            ("psd", padded(b"8BPS", 64), "image/vnd.adobe.photoshop"),
            (
                "7z",
                padded(&[0x37, 0x7A, 0xBC, 0xAF, 0x27, 0x1C], 64),
                "application/x-7z-compressed",
            ),
            (
                "rar",
                padded(b"Rar!\x1a\x07\x00", 64),
                "application/vnd.rar",
            ),
            ("gzip", padded(&[0x1F, 0x8B, 0x08], 64), "application/gzip"),
            ("bzip2", padded(b"BZh9", 64), "application/x-bzip2"),
            (
                "xz",
                padded(&[0xFD, 0x37, 0x7A, 0x58, 0x5A, 0x00], 64),
                "application/x-xz",
            ),
            (
                "zstd",
                padded(&[0x28, 0xB5, 0x2F, 0xFD], 64),
                "application/zstd",
            ),
        ];
        for (label, bytes, expected) in cases {
            assert_eq!(detect_content_type(&bytes), expected, "fixture {label}");
        }
    }

    #[test]
    fn detects_extensions_like_go() {
        assert_eq!(detect_extension(PNG_1X1).as_deref(), Some(".png"));
        assert_eq!(detect_extension(b"abc").as_deref(), Some(".txt"));
        assert_eq!(detect_extension(&[0x00, 0xff, 0x00]), None);
    }

    #[test]
    fn matches_mime_aliases() {
        assert!(mime_type_matches("image/jpg", "image/jpeg"));
        assert!(mime_type_matches("IMAGE/PNG; charset=binary", "image/png"));
        assert!(!mime_type_matches("image/png", "image/gif"));
        assert!(mime_allowed("image/jpeg", &[]));
        assert!(mime_allowed(
            "image/jpg",
            &["image/jpeg".to_string(), "image/png".to_string()]
        ));
        assert!(!mime_allowed(
            "application/pdf",
            &["image/jpeg".to_string()]
        ));
    }

    #[test]
    fn identifies_image_content_types() {
        for ct in IMAGE_CONTENT_TYPES {
            assert!(is_image_content_type(ct), "{ct}");
        }
        assert!(!is_image_content_type("image/bmp"));
        assert!(!is_image_content_type("text/plain"));
    }

    #[test]
    fn overrides_content_type_for_manual_extensions() {
        assert_eq!(
            serve_content_type("c/r/logo_ab12cd34ef.svg", "text/plain"),
            "image/svg+xml"
        );
        assert_eq!(
            serve_content_type("c/r/app_ab12cd34ef.js", "text/plain"),
            "text/javascript"
        );
        assert_eq!(
            serve_content_type("c/r/photo_ab12cd34ef.png", "image/png"),
            "image/png"
        );
        assert_eq!(extension_of("a/b/file.SVG").as_deref(), Some(".svg"));
    }

    #[test]
    fn builds_content_disposition_like_go() {
        assert_eq!(
            content_disposition("photo.png", false, "image/png"),
            "inline; filename=\"photo.png\""
        );
        assert_eq!(
            content_disposition("doc.pdf", false, "application/pdf"),
            "inline; filename=\"doc.pdf\""
        );
        assert_eq!(
            content_disposition("archive.zip", false, "application/zip"),
            "attachment; filename=\"archive.zip\""
        );
        assert_eq!(
            content_disposition("photo.png", true, "image/png"),
            "attachment; filename=\"photo.png\""
        );
        assert_eq!(
            content_disposition("a\"b\\c.png", false, "image/png"),
            "inline; filename=\"a\\\"b\\\\c.png\""
        );
    }

    #[test]
    fn encodes_rfc5987_filenames() {
        assert_eq!(
            encode_rfc5987_filename("photos/été.png"),
            "UTF-8''photos%2F%C3%A9t%C3%A9%2Epng"
        );
    }
}
