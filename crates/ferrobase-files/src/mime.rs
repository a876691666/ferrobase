//! Mime type detection and PocketBase-compatible serving helpers.
//!
//! PocketBase stores the *detected* content type of an upload (it ignores the
//! client-declared `Content-Type`), stores it in a `<filename>.attrs` sidecar
//! and later uses it to decide between `inline` and `attachment`
//! `Content-Disposition` values. The helpers in this module reproduce that
//! behavior without performing any HTTP work:
//!
//! - [`detect_content_type`] replays the `mimetype v1.4.16` signature tree:
//!   hand-ported container/XML/JSON/text signatures plus `infer`'s binary
//!   signatures, gated to the MIME types `mimetype` itself supports, then
//!   falls back to `application/octet-stream`;
//! - [`detect_content_type_with_name`] is the content-only alias PocketBase's
//!   `mimetype.Detect` implies (the upload filename never changes the stored
//!   type);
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
/// function reproduces that content-only behaviour for the formats PocketBase
/// recognizes:
///
/// - containers whose `mimetype` tree differs from `infer` are matched with
///   direct ports of `mimetype v1.4.16`: the ZIP container and its
///   Office/ODF/EPUB/APK/JAR/KMZ/Visio children, Ogg audio/video, animated
///   PNG, the EOT/TTC font headers and all OLE2 compound-file subtypes
///   (installer, Outlook message, Publisher, Word, Excel, PowerPoint);
/// - every other *binary* format is matched with `infer`, normalized to the
///   exact string `mimetype` reports, and **gated** to the MIME types
///   `mimetype` v1.4.16 actually supports. When `infer` recognizes a format
///   that `mimetype` does not (CR2 is the one case where the broader `mimetype`
///   signature wins, so it maps to `image/tiff`), PocketBase falls back to
///   `application/octet-stream` and so does this function;
/// - payloads without a binary signature go through the ported `mimetype`
///   text subtree, so `text/html`, `text/xml` and its XML sub-types
///   (RSS/Atom/KML/GPX/XLIFF/COLLADA/...), `application/json` and its
///   sub-types (GeoJSON/glTF/CycloneDX), `text/csv`, `image/svg+xml`, Netpbm,
///   RFC 822 mail, GEDCOM, shell scripts and friends keep `mimetype`'s type
///   *and* its charset parameter;
/// - unrecognized data is [`OCTET_STREAM`].
///
/// # Known deviations
///
/// The remaining gaps are deliberately explicit so a future ticket can close
/// an entry:
///
/// - OLE2 detection ports `mimetype`'s directory/CLSID, stream-name and
///   `SummaryInformation` checks, including the `NameOfApplication` fallback
///   for installer/Office files whose only identification is a property
///   stream (`SummaryInformation` / `DocumentSummaryInformation`, VT_LPSTR and
///   VT_LPWSTR values).
/// - `infer` is still the matcher for the binary formats `mimetype` supports
///   (images, audio, video, archives, executables, ...). The gate guarantees
///   the *set* of reachable types matches `mimetype`, but an individual magic
///   signature that only one of the two libraries accepts can still differ.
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
        && let Some(mime) = infer_fallback_content_type(&kind)
    {
        return mime;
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
/// ZIP-backed document type) first, then Ogg, PNG/APNG, gzip, the OLE2
/// compound-file family and the EOT/TTC font headers.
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
    if is_ole(bytes) {
        return Some(ole_content_type(bytes).to_string());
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
        // Unix archives: `infer` uses a descriptive alias, `mimetype` the
        // canonical `application/x-archive`.
        "application/x-unix-archive" => "application/x-archive",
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

/// Every MIME string `mimetype` v1.4.16 can return, generated from the
/// library's `supported_mimes.md` (201 entries, sorted).
///
/// This is the trust gate for `infer`: a format `mimetype` cannot identify
/// makes PocketBase store `application/octet-stream`, so Ferrobase must not
/// return `infer`'s more specific answer for it. See [`detect_content_type`].
const POCKETBASE_MIME_TYPES: [&str; 201] = [
    "application/atom+xml",
    "application/bufr",
    "application/cbor",
    "application/dicom",
    "application/epub+zip",
    "application/fits",
    "application/geo+json",
    "application/gml+xml",
    "application/gpx+xml",
    "application/grib",
    "application/gzip",
    "application/java-archive",
    "application/json",
    "application/lzip",
    "application/marc",
    "application/msword",
    "application/octet-stream",
    "application/ogg",
    "application/onenote",
    "application/owl+xml",
    "application/pdf",
    "application/pkcs7-signature",
    "application/postscript",
    "application/rss+xml",
    "application/tzif",
    "application/vnd.adobe.xfdf",
    "application/vnd.android.package-archive",
    "application/vnd.apache.parquet",
    "application/vnd.apple.mpegurl",
    "application/vnd.cyclonedx+json",
    "application/vnd.cyclonedx+xml",
    "application/vnd.debian.binary-package",
    "application/vnd.fdf",
    "application/vnd.framemaker",
    "application/vnd.garmin.tcx+xml",
    "application/vnd.google-earth.kml+xml",
    "application/vnd.google-earth.kmz",
    "application/vnd.lotus-1-2-3",
    "application/vnd.microsoft.portable-executable",
    "application/vnd.ms-cab-compressed",
    "application/vnd.ms-excel",
    "application/vnd.ms-fontobject",
    "application/vnd.ms-htmlhelp",
    "application/vnd.ms-outlook",
    "application/vnd.ms-package.3dmanufacturing-3dmodel+xml",
    "application/vnd.ms-powerpoint",
    "application/vnd.ms-publisher",
    "application/vnd.ms-visio.drawing.main+xml",
    "application/vnd.nintendo.snes.rom",
    "application/vnd.oasis.opendocument.chart",
    "application/vnd.oasis.opendocument.formula",
    "application/vnd.oasis.opendocument.graphics",
    "application/vnd.oasis.opendocument.graphics-template",
    "application/vnd.oasis.opendocument.presentation",
    "application/vnd.oasis.opendocument.presentation-template",
    "application/vnd.oasis.opendocument.spreadsheet",
    "application/vnd.oasis.opendocument.spreadsheet-template",
    "application/vnd.oasis.opendocument.text",
    "application/vnd.oasis.opendocument.text-template",
    "application/vnd.openxmlformats-officedocument.presentationml.presentation",
    "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
    "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
    "application/vnd.rar",
    "application/vnd.rn-realmedia-vbr",
    "application/vnd.shp",
    "application/vnd.shx",
    "application/vnd.sqlite3",
    "application/vnd.sun.xml.calc",
    "application/vnd.tcpdump.pcap",
    "application/vnd.wordperfect",
    "application/warc",
    "application/wasm",
    "application/x-7z-compressed",
    "application/x-amf",
    "application/x-archive",
    "application/x-bittorrent",
    "application/x-bytecode.python",
    "application/x-bzip2",
    "application/x-chrome-extension",
    "application/x-coredump",
    "application/x-cpio",
    "application/x-dbf",
    "application/x-elf",
    "application/x-executable",
    "application/x-installshield",
    "application/x-java-applet",
    "application/x-mach-binary",
    "application/x-mobipocket-ebook",
    "application/x-ms-installer",
    "application/x-ms-reader",
    "application/x-ms-shortcut",
    "application/x-msaccess",
    "application/x-ndjson",
    "application/x-object",
    "application/x-ole-storage",
    "application/x-os2-hlp",
    "application/x-os2-inf",
    "application/x-rpm",
    "application/x-sharedlib",
    "application/x-shockwave-flash",
    "application/x-subrip",
    "application/x-tar",
    "application/x-xar",
    "application/x-xliff+xml",
    "application/x-xz",
    "application/xhtml+xml",
    "application/zip",
    "application/zlib",
    "application/zstd",
    "audio/aac",
    "audio/aiff",
    "audio/amr",
    "audio/ape",
    "audio/basic",
    "audio/flac",
    "audio/midi",
    "audio/mp4",
    "audio/mpeg",
    "audio/musepack",
    "audio/ogg",
    "audio/qcelp",
    "audio/wav",
    "audio/x-m4a",
    "audio/x-unknown",
    "font/collection",
    "font/otf",
    "font/ttf",
    "font/woff",
    "font/woff2",
    "image/apng",
    "image/avif",
    "image/bmp",
    "image/bpg",
    "image/gif",
    "image/heic",
    "image/heic-sequence",
    "image/heif",
    "image/heif-sequence",
    "image/jp2",
    "image/jpeg",
    "image/jpm",
    "image/jpx",
    "image/jxl",
    "image/jxr",
    "image/jxs",
    "image/png",
    "image/svg+xml",
    "image/tiff",
    "image/vnd.adobe.photoshop",
    "image/vnd.djvu",
    "image/vnd.dwg",
    "image/vnd.dxf",
    "image/vnd.radiance",
    "image/webp",
    "image/x-gimp-gbr",
    "image/x-gimp-pat",
    "image/x-icns",
    "image/x-icon",
    "image/x-portable-arbitrarymap",
    "image/x-portable-bitmap",
    "image/x-portable-graymap",
    "image/x-portable-pixmap",
    "image/x-xcf",
    "image/x-xpixmap",
    "message/rfc822",
    "model/gltf+json",
    "model/gltf-binary",
    "model/vnd.collada+xml",
    "model/x3d+xml",
    "text/calendar",
    "text/csv",
    "text/html",
    "text/javascript",
    "text/plain",
    "text/rtf",
    "text/tab-separated-values",
    "text/vcard",
    "text/vnd.familysearch.gedcom",
    "text/vtt",
    "text/x-lua",
    "text/x-perl",
    "text/x-php",
    "text/x-python",
    "text/x-ruby",
    "text/x-shellscript",
    "text/x-tcl",
    "text/xml",
    "video/3gpp",
    "video/3gpp2",
    "video/matroska",
    "video/mj2",
    "video/mp4",
    "video/mpeg",
    "video/ogg",
    "video/quicktime",
    "video/vnd.dvb.file",
    "video/webm",
    "video/x-flv",
    "video/x-m4v",
    "video/x-ms-asf",
    "video/x-msvideo",
];

/// `true` when `mimetype` v1.4.16 can return `mime`.
fn is_pocketbase_mime(mime: &str) -> bool {
    POCKETBASE_MIME_TYPES.binary_search(&mime).is_ok()
}

/// Maps an `infer` detection to the stored content type, or `None` when
/// PocketBase's `mimetype` has no detector for it.
///
/// Returning `None` makes [`detect_content_type`] behave like PocketBase's
/// fallback (`application/octet-stream`, or the text subtree when the payload
/// is text). The CR2 exception exists because `mimetype` matches CR2 with its
/// earlier, broader TIFF signature, which reports `image/tiff`.
fn infer_fallback_content_type(kind: &infer::Type) -> Option<String> {
    let mime = normalize_infer_content_type(kind);
    if mime == "image/x-canon-cr2" {
        return Some("image/tiff".to_string());
    }
    is_pocketbase_mime(&mime).then_some(mime)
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

// ---------------------------------------------------------------------------
// OLE2 / Compound File Binary subtypes
// ---------------------------------------------------------------------------

/// OLE2 compound-file magic (`mimetype`'s `Ole` detector).
const OLE_MAGIC: [u8; 8] = [0xD0, 0xCF, 0x11, 0xE0, 0xA1, 0xB1, 0x1A, 0xE1];

/// `mimetype`'s directory-entry size and storage types.
const OLE_DIR_ENTRY_SIZE: usize = 128;
const OLE_USER_STORAGE: u8 = 1;
const OLE_USER_STREAM: u8 = 2;
const OLE_ROOT_STORAGE: u8 = 5;

/// Microsoft Installer root-storage CLSID, in on-disk byte order.
const MSI_ROOT_CLSID: &[u8] = &[
    0x84, 0x10, 0x0C, 0x00, 0x00, 0x00, 0x00, 0x00, 0xC0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x46,
];

/// Microsoft Outlook message CLSID (`Word.Document`-style prefix bytes).
const MSG_CLSID: &[u8] = &[
    0x0B, 0x0D, 0x02, 0x00, 0x00, 0x00, 0x00, 0x00, 0xC0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x46,
];

/// Excel 97-2003 root-storage CLSIDs (`mimetype`'s `Xls` check).
const XLS_CLSIDS: [&[u8]; 2] = [
    &[0x10, 0x08, 0x02, 0x00, 0x00, 0x00, 0x00, 0x00],
    &[0x20, 0x08, 0x02, 0x00, 0x00, 0x00, 0x00, 0x00],
];

/// Microsoft Publisher root-storage CLSID.
const PUB_CLSID: &[u8] = &[
    0x01, 0x12, 0x02, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0xC0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x46,
];

/// PowerPoint 97-2003 root-storage CLSIDs.
const PPT_CLSIDS: [&[u8]; 2] = [
    &[
        0x10, 0x8D, 0x81, 0x64, 0x9B, 0x4F, 0xCF, 0x11, 0x86, 0xEA, 0x00, 0xAA, 0x00, 0xB9, 0x29,
        0xE8,
    ],
    &[
        0x70, 0xAE, 0x7B, 0xEA, 0x3B, 0xFB, 0xCD, 0x11, 0xA9, 0x03, 0x00, 0xAA, 0x00, 0x51, 0x0E,
        0xA3,
    ],
];

/// Word 97-2003 root-storage CLSIDs (`Word.Document.8`, Word 6/7 and
/// `Word.Picture.8`).
const DOC_CLSIDS: [&[u8]; 3] = [
    &[
        0x06, 0x09, 0x02, 0x00, 0x00, 0x00, 0x00, 0x00, 0xC0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x46,
    ],
    &[
        0x00, 0x09, 0x02, 0x00, 0x00, 0x00, 0x00, 0x00, 0xC0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x46,
    ],
    &[
        0x07, 0x09, 0x02, 0x00, 0x00, 0x00, 0x00, 0x00, 0xC0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x46,
    ],
];

/// Excel 97-2003 BIFF sub-headers probed at offset 512.
const XLS_SUBHEADERS: [&[u8]; 7] = [
    &[0x09, 0x08, 0x10, 0x00, 0x00, 0x06, 0x05, 0x00],
    &[0xFD, 0xFF, 0xFF, 0xFF, 0x10],
    &[0xFD, 0xFF, 0xFF, 0xFF, 0x1F],
    &[0xFD, 0xFF, 0xFF, 0xFF, 0x22],
    &[0xFD, 0xFF, 0xFF, 0xFF, 0x23],
    &[0xFD, 0xFF, 0xFF, 0xFF, 0x28],
    &[0xFD, 0xFF, 0xFF, 0xFF, 0x29],
];

/// PowerPoint 97-2003 sub-headers probed at offset 512.
const PPT_SUBHEADERS: [&[u8]; 3] = [
    &[0xA0, 0x46, 0x1D, 0xF0],
    &[0x00, 0x6E, 0x1E, 0xF0],
    &[0x0F, 0x00, 0xE8, 0x03],
];

/// The UTF-16LE `WksSSWorkBook` marker `mimetype` searches from offset 1152.
const XLS_WIDE_MARKER: &[u8] = b"W\x00k\x00s\x00S\x00S\x00W\x00o\x00r\x00k\x00B\x00o\x00o\x00k";

/// The UTF-16LE `PowerPoint Document` marker searched from offset 1152.
const PPT_WIDE_MARKER: &[u8] =
    b"P\x00o\x00w\x00e\x00r\x00P\x00o\x00i\x00n\x00t\x00 \x00D\x00o\x00c\x00u\x00m\x00e\x00n\x00t";

/// Directory names of the property-set streams `mimetype` inspects first.
const SUMMARY_INFORMATION: &[u8] = b"\x05SummaryInformation";
const DOCUMENT_SUMMARY_INFORMATION: &[u8] = b"\x05DocumentSummaryInformation";

/// `mimetype`'s `SummaryInformation` property-set layout.
const SUMMARY_SECTION_DECL_OFFSET: usize = 0x1c;
const SUMMARY_PROPERTY_NAME_OF_APPLICATION: u32 = 0x12;
const SUMMARY_TYPE_MASK: u32 = 0x0fff;
const SUMMARY_TYPE_VECTOR: u32 = 0x1000;
const SUMMARY_TYPE_STRING_ASCII: u32 = 0x1e;
const SUMMARY_TYPE_STRING_WIDE: u32 = 0x1f;

/// `NameOfApplication` substrings -> OLE document type (`app2type`).
const OLE_APPLICATION_PATTERNS: [(&[u8], OleDocumentType); 8] = [
    (b"WORD", OleDocumentType::Doc),
    (b"EXCEL", OleDocumentType::Xls),
    (b"POWERPOINT", OleDocumentType::Ppt),
    (b"ADVANCED INSTALLER", OleDocumentType::Installer),
    (b"INSTALLSHIELD", OleDocumentType::Installer),
    (b"MICROSOFT PATCH COMPILER", OleDocumentType::Installer),
    (b"NANT", OleDocumentType::Installer),
    (b"WINDOWS INSTALLER", OleDocumentType::Installer),
];

/// Root-child name substrings -> OLE document type (`name2type`).
const OLE_STREAM_NAME_PATTERNS: [(&[u8], OleDocumentType); 5] = [
    (b"BOOK", OleDocumentType::Xls),
    (b"WORKBOOK", OleDocumentType::Xls),
    (b"WORDDOCUMENT", OleDocumentType::Doc),
    (b"POWERPOINT", OleDocumentType::Ppt),
    (b"DIGITALSIGNATURE", OleDocumentType::Installer),
];

/// The type `mimetype`'s CDF parser narrows an OLE2 file down to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum OleDocumentType {
    Generic,
    Installer,
    Doc,
    Ppt,
    Xls,
    Msg,
}

/// A parsed OLE2 directory plus the sectors needed to read stream contents.
struct OleDirectory<'a> {
    bytes: &'a [u8],
    sector_size: usize,
    mini_sector_size: usize,
    mini_stream_cutoff: usize,
    fat: Vec<i32>,
    /// Sector ids of the mini-stream FAT (Go's `ssatSecs`).
    mini_fat_sectors: Vec<i32>,
    root_stream_first: i32,
    root_stream_size: u32,
    root_uuid: [u8; 16],
    children: Vec<OleDirectoryEntry>,
}

struct OleDirectoryEntry {
    name: Vec<u8>,
    kind: u8,
    stream_first: i32,
    stream_size: u32,
}

impl OleDirectory<'_> {
    /// Ported `mimetype/internal/cdf.(*cdf).detect`, including the
    /// `SummaryInformation` `NameOfApplication` fallback.
    fn detect(&self) -> OleDocumentType {
        for stream_name in [SUMMARY_INFORMATION, DOCUMENT_SUMMARY_INFORMATION] {
            if let Some(detected) = self.detect_from_summary(stream_name) {
                return detected;
            }
        }
        self.children
            .iter()
            .find_map(ole_section_type)
            .unwrap_or(OleDocumentType::Generic)
    }

    /// Ported `detectFromSummary`: root CLSID, then the property stream's
    /// `NameOfApplication`, then the names of sibling root streams.
    ///
    /// `None` means the stream is absent, so the next summary stream is
    /// inspected. A present but unrecognized stream returns `Generic` and
    /// short-circuits the exact section-name fallback, exactly like Go.
    fn detect_from_summary(&self, stream_name: &[u8]) -> Option<OleDocumentType> {
        if self.root_uuid == MSI_ROOT_CLSID {
            return Some(OleDocumentType::Installer);
        }
        let raw = self.user_stream(stream_name)?;
        let app = ole_summary_app_name(&raw);
        if !app.is_empty()
            && let Some(detected) = ole_lookup_pattern(&app, &OLE_APPLICATION_PATTERNS)
        {
            return Some(detected);
        }
        for entry in &self.children {
            if entry.name.is_empty() {
                continue;
            }
            if let Some(detected) = ole_lookup_pattern(&entry.name, &OLE_STREAM_NAME_PATTERNS) {
                return Some(detected);
            }
        }
        Some(OleDocumentType::Generic)
    }

    /// Ported `(*cdf).userStream`: a root-level user stream's bytes.
    fn user_stream(&self, name: &[u8]) -> Option<Vec<u8>> {
        let entry = self
            .children
            .iter()
            .find(|entry| entry.kind == OLE_USER_STREAM && entry.name == name)?;
        Some(self.read_chain(entry.stream_first, entry.stream_size))
    }

    /// Ported `(*cdf).readChain`: short streams live in the root storage's
    /// mini-stream pool; long streams are ordinary sector chains.
    fn read_chain(&self, first: i32, size: u32) -> Vec<u8> {
        if size < self.mini_stream_cutoff as u32 && self.root_stream_first >= 0 {
            self.read_short_chain(first, size)
        } else {
            self.read_long_chain(first, size)
        }
    }

    /// Ported `(*cdf).readLong`: a sector chain truncated to `length`.
    fn read_long_chain(&self, first: i32, length: u32) -> Vec<u8> {
        let mut out = Vec::new();
        let max_sectors = self.bytes.len() / self.sector_size + 1;
        let mut sector_id = first;
        let mut visited = 0;
        while sector_id >= 0 && visited <= max_sectors {
            let Some(sector) = ole_sector(self.bytes, self.sector_size, sector_id) else {
                break;
            };
            out.extend_from_slice(sector);
            sector_id = self.fat.get(sector_id as usize).copied().unwrap_or(-1);
            visited += 1;
        }
        truncate_ole_stream(out, length)
    }

    /// Ported `(*cdf).readShort`: a chain of mini sectors in the pool.
    fn read_short_chain(&self, first: i32, length: u32) -> Vec<u8> {
        let pool = self.short_stream();
        if pool.is_empty() {
            return Vec::new();
        }
        let mut out = Vec::new();
        let mut sector_id = first;
        while sector_id >= 0 {
            let Ok(sector_start) = usize::try_from(sector_id) else {
                break;
            };
            let Some(offset) = sector_start.checked_mul(self.mini_sector_size) else {
                break;
            };
            let Some(end) = offset.checked_add(self.mini_sector_size) else {
                break;
            };
            if end > pool.len() {
                break;
            }
            out.extend_from_slice(&pool[offset..end]);
            if length > 0 && out.len() >= length as usize {
                break;
            }
            if out.len() >= pool.len() {
                break;
            }
            sector_id = self.mini_fat_entry(sector_id);
        }
        truncate_ole_stream(out, length)
    }

    /// The root storage's mini-stream pool (Go's `shortStream`).
    fn short_stream(&self) -> Vec<u8> {
        if self.root_stream_first < 0 {
            return Vec::new();
        }
        self.read_long_chain(self.root_stream_first, self.root_stream_size)
    }

    /// Ported `(*cdf).ssatAt`: one mini-FAT entry, or -1 past the chain end.
    fn mini_fat_entry(&self, index: i32) -> i32 {
        if index < 0 {
            return -1;
        }
        let per_sector = self.sector_size / 4;
        let sector_index = index as usize / per_sector;
        let Some(&sector_id) = self.mini_fat_sectors.get(sector_index) else {
            return -1;
        };
        let Some(sector) = ole_sector(self.bytes, self.sector_size, sector_id) else {
            return -1;
        };
        read_ole_sector_id(sector, index as usize % per_sector)
    }
}

/// Ported `lookupSection`: an exact (directory name, storage type) match.
fn ole_section_type(entry: &OleDirectoryEntry) -> Option<OleDocumentType> {
    match (entry.kind, entry.name.as_slice()) {
        (OLE_USER_STREAM, b"Book" | b"Workbook") => Some(OleDocumentType::Xls),
        (OLE_USER_STREAM, b"WordDocument") => Some(OleDocumentType::Doc),
        (OLE_USER_STREAM, b"PowerPoint Document") => Some(OleDocumentType::Ppt),
        (OLE_USER_STREAM, b"__properties_version1.0") => Some(OleDocumentType::Msg),
        (OLE_USER_STORAGE, b"__recip_version1.0_#00000000") => Some(OleDocumentType::Msg),
        _ => None,
    }
}

/// Truncate a chain read to the stream's declared length (Go's `length > 0`).
fn truncate_ole_stream(mut bytes: Vec<u8>, length: u32) -> Vec<u8> {
    if length > 0 && (length as usize) < bytes.len() {
        bytes.truncate(length as usize);
    }
    bytes
}

/// Ported `lookupSubstring`: first case-insensitive substring match wins.
fn ole_lookup_pattern(
    value: &[u8],
    patterns: &[(&[u8], OleDocumentType)],
) -> Option<OleDocumentType> {
    patterns.iter().find_map(|(needle, detected)| {
        value
            .windows(needle.len())
            .any(|window| window.eq_ignore_ascii_case(needle))
            .then_some(*detected)
    })
}

/// Ported `summaryAppName`: the printable `NameOfApplication` (0x12) value of
/// a `(Doc)SummaryInformation` property-set stream.
///
/// Only this one property is ever consulted; every malformed layout yields an
/// empty value so detection falls through to the stream-name scan like Go.
fn ole_summary_app_name(stream: &[u8]) -> Vec<u8> {
    if stream.len() < SUMMARY_SECTION_DECL_OFFSET + 20 {
        return Vec::new();
    }
    let Some(section_start) = read_u32_le(stream, SUMMARY_SECTION_DECL_OFFSET + 16)
        .and_then(|offset| usize::try_from(offset).ok())
    else {
        return Vec::new();
    };
    let Some(section_end) = section_start.checked_add(8) else {
        return Vec::new();
    };
    if section_end > stream.len() {
        return Vec::new();
    }
    let section = &stream[section_start..];
    let (Some(section_len), Some(property_count)) =
        (read_u32_le(section, 0), read_u32_le(section, 4))
    else {
        return Vec::new();
    };
    let section_len = section_len as usize;
    if section_len > section.len()
        || property_count > 1 << 16
        || 8 + 8 * u64::from(property_count) > section_len as u64
    {
        return Vec::new();
    }

    for index in 0..property_count {
        let base = 8 + 8 * index as usize;
        let Some(id) = read_u32_le(section, base) else {
            return Vec::new();
        };
        if id != SUMMARY_PROPERTY_NAME_OF_APPLICATION {
            continue;
        }
        let Some(offset) = read_u32_le(section, base + 4).and_then(|off| usize::try_from(off).ok())
        else {
            return Vec::new();
        };
        let Some(value_end) = offset.checked_add(8) else {
            return Vec::new();
        };
        if value_end > section_len {
            return Vec::new();
        }
        let Some(kind) = read_u32_le(section, offset) else {
            return Vec::new();
        };
        if kind & SUMMARY_TYPE_VECTOR != 0 {
            return Vec::new();
        }
        let step = match kind & SUMMARY_TYPE_MASK {
            SUMMARY_TYPE_STRING_ASCII => 1,
            SUMMARY_TYPE_STRING_WIDE => 2,
            _ => return Vec::new(),
        };
        let Some(string_len) = read_u32_le(section, offset + 4) else {
            return Vec::new();
        };
        let start = offset + 8;
        let end = start as u64 + u64::from(string_len) * step as u64;
        if end > section_len as u64 {
            return Vec::new();
        }
        return ole_printable_low_bytes(&section[start..end as usize], step);
    }

    Vec::new()
}

/// Ported `printableLowBytes`: keep printable lower bytes, stop at a NUL.
fn ole_printable_low_bytes(bytes: &[u8], step: usize) -> Vec<u8> {
    let mut output = Vec::with_capacity(bytes.len() / step);
    let mut index = 0;
    while index + step <= bytes.len() {
        let value = bytes[index];
        if value == 0 {
            break;
        }
        if (0x20..0x7f).contains(&value) {
            output.push(value);
        }
        index += step;
    }
    output
}

fn is_ole(bytes: &[u8]) -> bool {
    bytes.starts_with(&OLE_MAGIC)
}

/// Detects the OLE2 subtype in `mimetype`'s child order: msi, msg, xls, pub,
/// ppt, doc, then the generic `application/x-ole-storage`.
fn ole_content_type(bytes: &[u8]) -> &'static str {
    let detected = read_ole_directory(bytes)
        .map(|directory| directory.detect())
        .unwrap_or(OleDocumentType::Generic);
    if detected == OleDocumentType::Installer {
        return "application/x-ms-installer";
    }
    if ole_type_or_clsid(bytes, detected, OleDocumentType::Msg, &[MSG_CLSID]) {
        return "application/vnd.ms-outlook";
    }
    if ole_type_or_clsid(bytes, detected, OleDocumentType::Xls, &XLS_CLSIDS)
        || ole_has_subheader(bytes, &XLS_SUBHEADERS)
        || ole_contains_wide_marker(bytes, XLS_WIDE_MARKER)
    {
        return "application/vnd.ms-excel";
    }
    if match_ole_clsid(bytes, PUB_CLSID) {
        return "application/vnd.ms-publisher";
    }
    if ole_type_or_clsid(bytes, detected, OleDocumentType::Ppt, &PPT_CLSIDS)
        || ole_has_subheader(bytes, &PPT_SUBHEADERS)
        || ole_contains_wide_marker(bytes, PPT_WIDE_MARKER)
    {
        return "application/vnd.ms-powerpoint";
    }
    if ole_type_or_clsid(bytes, detected, OleDocumentType::Doc, &DOC_CLSIDS) {
        return "application/msword";
    }
    "application/x-ole-storage"
}

/// Ported `mimetype` `cdfOrClsid`.
fn ole_type_or_clsid(
    bytes: &[u8],
    detected: OleDocumentType,
    expected: OleDocumentType,
    clsids: &[&[u8]],
) -> bool {
    if detected == expected {
        return true;
    }
    detected == OleDocumentType::Generic && clsids.iter().any(|clsid| match_ole_clsid(bytes, clsid))
}

/// Ported `mimetype` `matchOleClsid`: browse to the root storage's directory
/// entry through the header's first-sector pointer and compare its CLSID.
fn match_ole_clsid(bytes: &[u8], clsid: &[u8]) -> bool {
    if bytes.len() < 512 {
        return false;
    }
    let sector_length: i64 = if bytes[26] == 0x04 && bytes[27] == 0x00 {
        4096
    } else {
        512
    };
    let Some(first_sector) = read_u32_le(bytes, 48) else {
        return false;
    };
    let clsid_offset = sector_length * (1 + i64::from(first_sector)) + 80;
    let Ok(offset) = usize::try_from(clsid_offset) else {
        return false;
    };
    // Go requires at least 16 bytes after the CLSID offset regardless of how
    // many bytes the specific CLSID compares.
    let Some(end) = offset.checked_add(16) else {
        return false;
    };
    if bytes.len() <= end {
        return false;
    }
    bytes
        .get(offset..offset + clsid.len())
        .is_some_and(|candidate| candidate == clsid)
}

/// `true` when one of `headers` starts the data at offset 512.
fn ole_has_subheader(bytes: &[u8], headers: &[&[u8]]) -> bool {
    let Some(rest) = bytes.get(512..) else {
        return false;
    };
    headers.iter().any(|header| rest.starts_with(header))
}

/// Ported `bytes.Contains(raw[1152:min(4096, len)], marker)`.
fn ole_contains_wide_marker(bytes: &[u8], marker: &[u8]) -> bool {
    let end = bytes.len().min(DETECTION_SNIFF_LEN);
    if end <= 1152 {
        return false;
    }
    find_subslice(&bytes[1152..end], marker).is_some()
}

/// Minimal CDF directory reader (ported from `mimetype/internal/cdf`).
fn read_ole_directory(bytes: &[u8]) -> Option<OleDirectory<'_>> {
    if bytes.len() < 512 || !is_ole(bytes) {
        return None;
    }
    let sector_shift = read_u16_le(bytes, 30)?;
    let mini_sector_shift = read_u16_le(bytes, 32)?;
    if sector_shift > 20 || mini_sector_shift > 20 {
        return None;
    }
    let sector_size = 1usize << sector_shift;
    let mini_sector_size = 1usize << mini_sector_shift;
    if sector_size < OLE_DIR_ENTRY_SIZE {
        return None;
    }
    let mini_stream_cutoff = read_u32_le(bytes, 56)? as usize;
    let first_dir = read_u32_le(bytes, 48)? as i32;
    let first_mini_fat = read_u32_le(bytes, 60)? as i32;
    let first_msat = read_u32_le(bytes, 68)? as i32;
    let msat_sectors = read_u32_le(bytes, 72)?;
    let fat_sectors = read_ole_difat(bytes, sector_size, first_msat, msat_sectors);
    let fat = read_ole_fat(bytes, sector_size, &fat_sectors);
    let mini_fat_sectors = read_ole_mini_fat(bytes, sector_size, &fat, first_mini_fat);
    let dir_raw = read_ole_chain(bytes, sector_size, &fat, first_dir);
    let count = dir_raw.len() / OLE_DIR_ENTRY_SIZE;
    if count == 0 {
        return None;
    }
    let mut root_uuid = [0u8; 16];
    let mut root_child = None;
    let mut root_stream_first = -1;
    let mut root_stream_size = 0;
    for index in 0..count {
        let entry = &dir_raw[index * OLE_DIR_ENTRY_SIZE..][..OLE_DIR_ENTRY_SIZE];
        if entry[66] != OLE_ROOT_STORAGE {
            continue;
        }
        root_uuid.copy_from_slice(&entry[80..96]);
        root_child = Some(read_u32_le(entry, 76)? as i32);
        let stream_first = read_u32_le(entry, 116)? as i32;
        if stream_first >= 0 {
            root_stream_first = stream_first;
            root_stream_size = read_u32_le(entry, 120)?;
        }
        break;
    }
    let root_child = root_child?;
    let children = read_ole_children(&dir_raw, count, root_child);
    Some(OleDirectory {
        bytes,
        sector_size,
        mini_sector_size,
        mini_stream_cutoff,
        fat,
        mini_fat_sectors,
        root_stream_first,
        root_stream_size,
        root_uuid,
        children,
    })
}

/// Ported `(*cdf).buildSSAT`: sector ids of the mini-stream FAT chain.
fn read_ole_mini_fat(bytes: &[u8], sector_size: usize, fat: &[i32], first: i32) -> Vec<i32> {
    let mut sector_ids = Vec::new();
    let max_ids = bytes.len() / sector_size + 1;
    let mut sector_id = first;
    while sector_id >= 0 {
        if sector_id as usize >= fat.len() || sector_ids.len() > max_ids {
            break;
        }
        if ole_sector(bytes, sector_size, sector_id).is_none() {
            break;
        }
        sector_ids.push(sector_id);
        sector_id = fat.get(sector_id as usize).copied().unwrap_or(-1);
    }
    sector_ids
}

/// Ported `mimetype` `buildSAT` DIFAT walk (header block plus any extension).
fn read_ole_difat(
    bytes: &[u8],
    sector_size: usize,
    first_msat: i32,
    msat_sectors: u32,
) -> Vec<i32> {
    let mut ids = Vec::with_capacity(109);
    for index in 0..109 {
        let Some(value) = read_u32_le(bytes, 76 + 4 * index) else {
            break;
        };
        ids.push(value as i32);
    }
    if first_msat < 0 || msat_sectors == 0 {
        return ids;
    }
    let per_sector = sector_size / 4 - 1;
    let mut next = first_msat;
    for _ in 0..msat_sectors {
        if next < 0 {
            break;
        }
        let Some(sector) = ole_sector(bytes, sector_size, next) else {
            break;
        };
        let entries = sector.len() / 4;
        for index in 0..entries.min(per_sector) {
            let start = index * 4;
            let value = u32::from_le_bytes([
                sector[start],
                sector[start + 1],
                sector[start + 2],
                sector[start + 3],
            ]);
            ids.push(value as i32);
        }
        if entries <= per_sector {
            break;
        }
        next = read_ole_sector_id(sector, per_sector);
    }
    ids
}

/// Materializes the FAT entries reachable through the DIFAT sector list.
fn read_ole_fat(bytes: &[u8], sector_size: usize, fat_sectors: &[i32]) -> Vec<i32> {
    let per_sector = sector_size / 4;
    let mut fat = Vec::new();
    for &sector_id in fat_sectors {
        if sector_id < 0 {
            break;
        }
        let Some(sector) = ole_sector(bytes, sector_size, sector_id) else {
            break;
        };
        let entries = sector.len() / 4;
        for index in 0..entries {
            fat.push(read_ole_sector_id(sector, index));
        }
        if entries < per_sector {
            break;
        }
    }
    fat
}

fn read_ole_sector_id(sector: &[u8], index: usize) -> i32 {
    let start = index * 4;
    match sector.get(start..start + 4) {
        Some(value) => i32::from_le_bytes([value[0], value[1], value[2], value[3]]),
        None => -1,
    }
}

/// Reads an OLE2 sector chain, stopping on an invalid/negative sector id.
fn read_ole_chain(bytes: &[u8], sector_size: usize, fat: &[i32], start: i32) -> Vec<u8> {
    let max_sectors = bytes.len() / sector_size + 1;
    let mut out = Vec::new();
    let mut sector_id = start;
    let mut visited = 0;
    while sector_id >= 0 && visited <= max_sectors {
        let Some(sector) = ole_sector(bytes, sector_size, sector_id) else {
            break;
        };
        out.extend_from_slice(sector);
        sector_id = fat.get(sector_id as usize).copied().unwrap_or(-1);
        visited += 1;
    }
    out
}

fn ole_sector(bytes: &[u8], sector_size: usize, sector_id: i32) -> Option<&[u8]> {
    let sector_id = usize::try_from(sector_id).ok()?;
    let offset = sector_size.checked_mul(sector_id.checked_add(1)?)?;
    if offset >= bytes.len() {
        return None;
    }
    let end = (offset + sector_size).min(bytes.len());
    if end - offset < 4 {
        return None;
    }
    Some(&bytes[offset..end])
}

/// Walks the root storage's red-black sibling tree (flat fallback when the
/// root entry has no usable child pointer), mirroring `rootChildIter`.
fn read_ole_children(dir_raw: &[u8], count: usize, root_child: i32) -> Vec<OleDirectoryEntry> {
    let mut children = Vec::new();
    if root_child >= 0 && (root_child as usize) < count {
        let mut stack = vec![root_child];
        let mut visited = 0;
        while let Some(id) = stack.pop() {
            if id < 0 || id as usize >= count {
                continue;
            }
            visited += 1;
            if visited > count {
                break;
            }
            let entry = &dir_raw[id as usize * OLE_DIR_ENTRY_SIZE..][..OLE_DIR_ENTRY_SIZE];
            for sibling in [read_u32_le(entry, 68), read_u32_le(entry, 72)] {
                if let Some(sibling) = sibling
                    && (sibling as i32) >= 0
                    && stack.len() < 64
                {
                    stack.push(sibling as i32);
                }
            }
            children.push(ole_directory_entry(entry));
        }
    } else {
        for index in 0..count {
            let entry = &dir_raw[index * OLE_DIR_ENTRY_SIZE..][..OLE_DIR_ENTRY_SIZE];
            children.push(ole_directory_entry(entry));
        }
    }
    children
}

fn ole_directory_entry(raw: &[u8]) -> OleDirectoryEntry {
    let name_len = usize::from(read_u16_le(raw, 64).unwrap_or(0)).min(64);
    let mut name = Vec::new();
    for index in 0..name_len / 2 {
        let lo = raw[2 * index];
        let hi = raw[2 * index + 1];
        if lo == 0 && hi == 0 {
            break;
        }
        name.push(lo);
    }
    OleDirectoryEntry {
        name,
        kind: raw[66],
        stream_first: read_u32_le(raw, 116).unwrap_or(0xffff_fffe) as i32,
        stream_size: read_u32_le(raw, 120).unwrap_or(0),
    }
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
    let subtype = pocketbase_text_subtype(bytes);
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
fn pocketbase_text_subtype(bytes: &[u8]) -> &'static str {
    let prefix = sniff(bytes);
    if is_svg(prefix) {
        return "image/svg+xml";
    }
    if is_html(prefix) {
        return "text/html";
    }
    if is_xml(prefix) {
        if let Some(subtype) = xml_subtype(prefix) {
            return subtype;
        }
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
        if let Some(subtype) = json_subtype(bytes) {
            return subtype;
        }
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
    if let Some(netpbm) = netpbm_content_type(prefix) {
        return netpbm;
    }
    if is_rfc822(prefix) {
        return "message/rfc822";
    }
    if is_gedcom(prefix) {
        return "text/vnd.familysearch.gedcom";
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

/// The `mimetype` XML sub-tree, in `tree.go` order after the `text/xml` node.
///
/// Every check searches the first 512 bytes after the leading-whitespace trim
/// (`xml()` + `xmlCheck` in `mimetype/internal/magic`), and the namespace
/// variants must appear after the local name.
fn xml_subtype(prefix: &[u8]) -> Option<&'static str> {
    let raw = trim_start_ws(prefix);
    let window = &raw[..raw.len().min(512)];
    if xml_local(window, b"<rss") {
        return Some("application/rss+xml");
    }
    if xml_local_before_namespace(window, b"<feed", b"xmlns=\"http://www.w3.org/2005/Atom\"") {
        return Some("application/atom+xml");
    }
    if xml_local_before_namespace(
        window,
        b"<X3D",
        b"xmlns:xsd=\"http://www.w3.org/2001/XMLSchema-instance\"",
    ) {
        return Some("model/x3d+xml");
    }
    const KML_NAMESPACES: [&[u8]; 4] = [
        b"xmlns=\"http://www.opengis.net/kml/2.2\"",
        b"xmlns=\"http://earth.google.com/kml/2.0\"",
        b"xmlns=\"http://earth.google.com/kml/2.1\"",
        b"xmlns=\"http://earth.google.com/kml/2.2\"",
    ];
    if KML_NAMESPACES
        .iter()
        .any(|xmlns| xml_local_before_namespace(window, b"<kml", xmlns))
    {
        return Some("application/vnd.google-earth.kml+xml");
    }
    if xml_local_before_namespace(
        window,
        b"<xliff",
        b"xmlns=\"urn:oasis:names:tc:xliff:document:1.2\"",
    ) {
        return Some("application/x-xliff+xml");
    }
    if xml_local_before_namespace(
        window,
        b"<COLLADA",
        b"xmlns=\"http://www.collada.org/2005/11/COLLADASchema\"",
    ) {
        return Some("model/vnd.collada+xml");
    }
    const GML_NAMESPACES: [&[u8]; 3] = [
        b"xmlns:gml=\"http://www.opengis.net/gml\"",
        b"xmlns:gml=\"http://www.opengis.net/gml/3.2\"",
        b"xmlns:gml=\"http://www.opengis.net/gml/3.3/exr\"",
    ];
    if GML_NAMESPACES
        .iter()
        .any(|xmlns| xml_namespace(window, xmlns))
    {
        return Some("application/gml+xml");
    }
    if xml_local_before_namespace(
        window,
        b"<gpx",
        b"xmlns=\"http://www.topografix.com/GPX/1/1\"",
    ) {
        return Some("application/gpx+xml");
    }
    if xml_local_before_namespace(
        window,
        b"<TrainingCenterDatabase",
        b"xmlns=\"http://www.garmin.com/xmlschemas/TrainingCenterDatabase/v2\"",
    ) {
        return Some("application/vnd.garmin.tcx+xml");
    }
    if xml_local(window, b"<amf") {
        return Some("application/x-amf");
    }
    if xml_local_before_namespace(
        window,
        b"<model",
        b"xmlns=\"http://schemas.microsoft.com/3dmanufacturing/core/2015/02\"",
    ) {
        return Some("application/vnd.ms-package.3dmanufacturing-3dmodel+xml");
    }
    if xml_local_before_namespace(window, b"<xfdf", b"xmlns=\"http://ns.adobe.com/xfdf/\"") {
        return Some("application/vnd.adobe.xfdf");
    }
    if xml_local_before_namespace(
        window,
        b"<Ontology",
        b"xmlns=\"http://www.w3.org/2002/07/owl#\"",
    ) {
        return Some("application/owl+xml");
    }
    if xml_local_before_namespace(window, b"<bom", b"xmlns=\"http://cyclonedx.org/schema/bom/") {
        return Some("application/vnd.cyclonedx+xml");
    }
    None
}

/// Ported `xmlSig` with a local name and no namespace: the element must not be
/// the very first byte.
fn xml_local(window: &[u8], local_name: &[u8]) -> bool {
    find_subslice(window, local_name).is_some_and(|index| index > 0)
}

/// Ported `xmlSig` with only a namespace: the namespace must not be the very
/// first bytes of the window.
fn xml_namespace(window: &[u8], xmlns: &[u8]) -> bool {
    find_subslice(window, xmlns).is_some_and(|index| index > 0)
}

/// Ported `xmlSig` with both a local name and a namespace: the local name must
/// appear before the namespace.
fn xml_local_before_namespace(window: &[u8], local_name: &[u8], xmlns: &[u8]) -> bool {
    match (
        find_subslice(window, local_name),
        find_subslice(window, xmlns),
    ) {
        (Some(local), Some(namespace)) => local < namespace,
        _ => false,
    }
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
    if serde_json::from_slice::<serde_json::Value>(trimmed).is_ok() {
        return true;
    }
    // Go's tolerant parser accepts a document that was cut by the 4096-byte
    // window when it consumed the whole window; reparsing the window with the
    // missing closers is the equivalent structural check.
    bytes.len() >= DETECTION_SNIFF_LEN && json_repairable(trimmed)
}

/// The `mimetype` JSON sub-tree (`geoJSON`, `har`, `gltf`, `cdxJSON`).
///
/// A HAR file reports `application/json`, the same as its parent, so only the
/// three distinct types are returned here. The queries follow
/// `mimetype/internal/json`: GeoJSON needs a matching `type` string, glTF an
/// `asset.version` of `"1.0"`/`"2.0"` and CycloneDX a `bomFormat` of
/// `"CycloneDX"`.
fn json_subtype(bytes: &[u8]) -> Option<&'static str> {
    let value = parse_json_window(bytes)?;
    let object = value.as_object()?;
    if object
        .get("type")
        .and_then(serde_json::Value::as_str)
        .is_some_and(|geometry| {
            matches!(
                geometry,
                "Feature"
                    | "FeatureCollection"
                    | "Point"
                    | "LineString"
                    | "Polygon"
                    | "MultiPoint"
                    | "MultiLineString"
                    | "MultiPolygon"
                    | "GeometryCollection"
            )
        })
    {
        return Some("application/geo+json");
    }
    if object
        .get("asset")
        .and_then(|asset| asset.get("version"))
        .and_then(serde_json::Value::as_str)
        .is_some_and(|version| version == "1.0" || version == "2.0")
    {
        return Some("model/gltf+json");
    }
    if object.get("bomFormat").and_then(serde_json::Value::as_str) == Some("CycloneDX") {
        return Some("application/vnd.cyclonedx+json");
    }
    None
}

/// Parses the detection window as JSON, repairing the final 4096-byte cut the
/// way `mimetype`'s tolerant parser does.
///
/// `mimetype` only reports a JSON sub-type for a truncated document when its
/// parser consumed the whole 4096-byte window, so the closers are appended when
/// the window was cut inside a string/array/object.
fn parse_json_window(bytes: &[u8]) -> Option<serde_json::Value> {
    let window = sniff(bytes);
    if let Ok(value) = serde_json::from_slice(window) {
        return Some(value);
    }
    if bytes.len() < DETECTION_SNIFF_LEN {
        return None;
    }
    parse_json_tolerant(window)
}

/// `true` when the JSON document can be completed by appending the missing
/// closers (Go accepts a document whose parser consumed the whole window).
fn json_repairable(bytes: &[u8]) -> bool {
    parse_json_tolerant(bytes).is_some()
}

/// Parses a possibly truncated JSON prefix the way `mimetype`'s tolerant
/// parser accepts it.
fn parse_json_tolerant(bytes: &[u8]) -> Option<serde_json::Value> {
    if let Ok(value) = serde_json::from_slice(bytes) {
        return Some(value);
    }
    let repaired = close_truncated_json(bytes);
    if let Ok(value) = serde_json::from_slice(&repaired) {
        return Some(value);
    }
    // A number cut by the 4096-byte window can be too long for serde_json's
    // numeric range; Go's parser only validates the digit syntax, so collapse
    // the trailing number to a small literal before closing the document.
    let end = bytes.len();
    let start = bytes
        .iter()
        .rposition(|byte| !matches!(byte, b'0'..=b'9' | b'-' | b'+' | b'.' | b'e' | b'E'))
        .map_or(0, |index| index + 1);
    if start >= end {
        return None;
    }
    let mut collapsed = bytes[..start].to_vec();
    collapsed.push(b'0');
    serde_json::from_slice(&close_truncated_json(&collapsed)).ok()
}

/// Appends the closers missing from a 4096-byte-truncated JSON document.
///
/// A cut inside an object key is repaired as `"key":null`; a cut inside a
/// value only needs its closing quote. This mirrors the tolerant parser of
/// `mimetype/internal/json`, which counts every consumed byte (including a
/// partially read string) before falling back to the parent type.
fn close_truncated_json(window: &[u8]) -> Vec<u8> {
    let mut stack: Vec<u8> = Vec::new();
    let mut in_string = false;
    let mut string_is_key = false;
    let mut escaped = false;
    // Last structural byte seen outside a string: `{`/`,` mean the next string
    // is an object key, `:` means it is a value.
    let mut last_significant = None;
    for &byte in window {
        if in_string {
            if escaped {
                escaped = false;
            } else if byte == b'\\' {
                escaped = true;
            } else if byte == b'"' {
                in_string = false;
            }
            continue;
        }
        match byte {
            b'"' => {
                in_string = true;
                string_is_key = matches!(last_significant, Some(b'{' | b','));
            }
            b'{' => {
                stack.push(b'}');
                last_significant = Some(byte);
            }
            b'[' => {
                stack.push(b']');
                last_significant = Some(byte);
            }
            b'}' | b']' => {
                stack.pop();
                last_significant = Some(byte);
            }
            b',' | b':' => last_significant = Some(byte),
            byte if !is_ascii_ws(byte) => last_significant = Some(byte),
            _ => {}
        }
    }
    let mut repaired = window.to_vec();
    if in_string {
        repaired.push(b'"');
        if string_is_key {
            repaired.extend_from_slice(b":null");
        }
    }
    while let Some(close) = stack.pop() {
        repaired.push(close);
    }
    repaired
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
                if is_last && truncated && (error.is_eof() || json_repairable(line.as_bytes())) {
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

/// Ported `mimetype` Netpbm detectors (`NetPBM`/`NetPGM`/`NetPPM`/`NetPAM`).
fn netpbm_content_type(bytes: &[u8]) -> Option<&'static str> {
    if netpbm_matrix(bytes, b"P1\n", b"P4\n") {
        return Some("image/x-portable-bitmap");
    }
    if netpbm_matrix(bytes, b"P2\n", b"P5\n") {
        return Some("image/x-portable-graymap");
    }
    if netpbm_matrix(bytes, b"P3\n", b"P6\n") {
        return Some("image/x-portable-pixmap");
    }
    if is_netpam(bytes) {
        return Some("image/x-portable-arbitrarymap");
    }
    None
}

/// Ported `mimetype` `netp`: skip comment/blank lines, then require positive
/// integer width and height on the first data line.
fn netpbm_matrix(bytes: &[u8], ascii: &[u8], binary: &[u8]) -> bool {
    let Some(mut remaining) = bytes
        .strip_prefix(ascii)
        .or_else(|| bytes.strip_prefix(binary))
    else {
        return false;
    };
    for _ in 0..128 {
        let (line, rest) = next_line(remaining);
        remaining = rest;
        if line.starts_with(b"#") {
            continue;
        }
        let line = trim_start_ws(line);
        if !line.is_empty() {
            let mut fields = line.split(|byte| is_ascii_ws(*byte));
            let width = fields.next().and_then(parse_positive_integer);
            let height = fields.next().and_then(parse_positive_integer);
            return matches!((width, height), (Some(width), Some(height)) if width > 0 && height > 0);
        }
        if remaining.is_empty() {
            return false;
        }
    }
    false
}

/// Ported `mimetype` `NetPAM` header walk.
fn is_netpam(bytes: &[u8]) -> bool {
    let Some(mut remaining) = bytes.strip_prefix(b"P7\n") else {
        return false;
    };
    let mut width = false;
    let mut height = false;
    let mut depth = false;
    let mut maxval = false;
    for _ in 0..128 {
        let (line, rest) = next_line(remaining);
        remaining = rest;
        if line.is_empty() || line.starts_with(b"#") {
            if remaining.is_empty() {
                return false;
            }
            continue;
        }
        if line.starts_with(b"TUPLTYPE") {
            continue;
        }
        if line.starts_with(b"WIDTH ") {
            width = true;
        } else if line.starts_with(b"HEIGHT ") {
            height = true;
        } else if line.starts_with(b"DEPTH ") {
            depth = true;
        } else if line.starts_with(b"MAXVAL ") {
            maxval = true;
        } else if line.starts_with(b"ENDHDR") {
            return width && height && depth && maxval;
        }
    }
    false
}

fn parse_positive_integer(value: &[u8]) -> Option<i64> {
    std::str::from_utf8(value).ok()?.parse::<i64>().ok()
}

/// The first-line hints `mimetype`'s `RFC822` detector uses, with the flags
/// that decide case sensitivity.
const RFC822_HINTS: [(&[u8], bool); 16] = [
    (b"Message-ID: ", true),
    (b"From: ", false),
    (b"To: ", false),
    (b"CC: ", true),
    (b"Date: ", false),
    (b"Subject: ", false),
    (b"Received: ", false),
    (b"Relay-Version: ", false),
    (b"#! rnews", false),
    (b"N#! rnews", false),
    (b"Forward to", false),
    (b"Pipe to", false),
    (b"DELIVERED-TO: ", true),
    (b"RETURN-PATH: ", true),
    (b"Content-Type: ", false),
    (b"Content-Transfer-Encoding: ", false),
];

/// Ported `mimetype` `RFC822`: a hint on the first line and another one within
/// the following 20 lines.
fn is_rfc822(bytes: &[u8]) -> bool {
    let (first, mut remaining) = next_line(bytes);
    if !line_has_rfc822_hint(first) {
        return false;
    }
    for _ in 0..20 {
        let (line, rest) = next_line(remaining);
        if line_has_rfc822_hint(line) {
            return true;
        }
        remaining = rest;
    }
    false
}

fn line_has_rfc822_hint(line: &[u8]) -> bool {
    RFC822_HINTS.iter().any(|(hint, ignore_case)| {
        let prefix = line.get(..hint.len()).unwrap_or(line);
        if *ignore_case {
            prefix.eq_ignore_ascii_case(hint)
        } else {
            prefix == *hint
        }
    })
}

/// Ported `mimetype` `GEDCOM`: `0 HEAD` then `1 GEDC` within the first 4096
/// bytes (after an optional BOM and leading whitespace).
fn is_gedcom(bytes: &[u8]) -> bool {
    if bytes.is_empty() {
        return false;
    }
    let raw = &bytes[..bytes.len().min(DETECTION_SNIFF_LEN)];
    let raw = strip_utf8_bom(raw);
    let raw = raw
        .strip_prefix(&[0xFE, 0xFF])
        .or_else(|| raw.strip_prefix(&[0xFF, 0xFE]))
        .unwrap_or(raw);
    let (first, mut remaining) = next_line(trim_start_ws(raw));
    if first != b"0 HEAD" {
        return false;
    }
    for _ in 0..10 {
        let (line, rest) = next_line(remaining);
        if line == b"1 GEDC" {
            return true;
        }
        remaining = rest;
    }
    false
}

/// Mirrors `scan.Bytes.Line`: split at `\n`, strip a trailing `\r`, and return
/// the remaining bytes.
fn next_line(bytes: &[u8]) -> (&[u8], &[u8]) {
    match find_subslice(bytes, b"\n") {
        Some(index) => {
            let line = &bytes[..index];
            let line = line.strip_suffix(b"\r").unwrap_or(line);
            (line, &bytes[index + 1..])
        }
        None => (bytes, &[]),
    }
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

    /// Edge cases the corpus cannot express as standalone payloads: BOM
    /// handling, truncated JSON beyond the 4096-byte window, binary Netpbm
    /// (rejected by `mimetype`'s text gate before its detector runs) and XML
    /// sub-types dropping the parent's charset. Expected values captured from
    /// the Go oracle (`mimetype` v1.4.16).
    #[test]
    fn detects_go_mimetype_subtype_edge_cases() {
        let mut bom_rss = vec![0xEF, 0xBB, 0xBF];
        bom_rss.extend_from_slice(b"<?xml version=\"1.0\"?><rss version=\"2.0\"></rss>");

        let geo_prefix = b"{\"type\":\"Feature\",\"geometry\":{\"type\":\"Point\",\"coordinates\":[0,0]},\"properties\":{\"pad\":\"";
        let mut truncated_geo = geo_prefix.to_vec();
        truncated_geo.resize(DETECTION_SNIFF_LEN, b'a');

        let gltf_prefix = b"{\"asset\":{\"version\":\"2.0\"},\"pad\":\"";
        let mut truncated_gltf = gltf_prefix.to_vec();
        truncated_gltf.resize(DETECTION_SNIFF_LEN, b'a');

        let mut truncated_key = b"{\"foo".to_vec();
        truncated_key.resize(DETECTION_SNIFF_LEN, b'a');
        let mut truncated_number = b"{\"a\":".to_vec();
        truncated_number.resize(DETECTION_SNIFF_LEN, b'1');
        let mut truncated_geo_key = b"{\"type\":\"Feature\",\"pad".to_vec();
        truncated_geo_key.resize(DETECTION_SNIFF_LEN, b'a');

        let mut utf16_rss = vec![0xFF, 0xFE];
        for unit in "<?xml version=\"1.0\"?><rss></rss>".encode_utf16() {
            utf16_rss.extend_from_slice(&unit.to_le_bytes());
        }

        let cases: Vec<(&str, Vec<u8>, &str)> = vec![
            ("bom-prefixed rss", bom_rss, "application/rss+xml"),
            (
                "rss keeps its type, dropping the xml charset",
                br#"<?xml version="1.0" encoding="ISO-8859-1"?><rss version="2.0"></rss>"#.to_vec(),
                "application/rss+xml",
            ),
            (
                "rss without an xml declaration is plain text",
                b"<rss version=\"2.0\"></rss>".to_vec(),
                "text/plain; charset=utf-8",
            ),
            (
                "utf-16 xml is plain text with a charset",
                utf16_rss,
                "text/plain; charset=utf-16le",
            ),
            (
                "geojson cut inside a later string at the window",
                truncated_geo,
                "application/geo+json",
            ),
            (
                "gltf cut inside a later string at the window",
                truncated_gltf,
                "model/gltf+json",
            ),
            (
                "json cut inside an object key at the window",
                truncated_key,
                "application/json",
            ),
            (
                "json cut inside a number at the window",
                truncated_number,
                "application/json",
            ),
            (
                "geojson cut inside a later key at the window",
                truncated_geo_key,
                "application/geo+json",
            ),
            (
                "binary pbm never reaches the netpbm detector",
                b"P4\n2 2\n\xC0\x00".to_vec(),
                "application/octet-stream",
            ),
            (
                "binary pam never reaches the netpbm detector",
                b"P7\nWIDTH 1\nHEIGHT 1\nDEPTH 3\nMAXVAL 255\nENDHDR\n\x00\x00\x00".to_vec(),
                "application/octet-stream",
            ),
        ];
        for (label, bytes, expected) in cases {
            assert_eq!(detect_content_type(&bytes), expected, "fixture {label}");
        }
    }

    /// The `infer` trust gate is a binary search; a hand-edited list that is
    /// no longer sorted would silently reject every format.
    #[test]
    fn pocketbase_mime_gate_is_sorted_and_unique() {
        assert!(
            POCKETBASE_MIME_TYPES
                .windows(2)
                .all(|pair| pair[0] < pair[1]),
            "POCKETBASE_MIME_TYPES must be sorted and duplicate-free"
        );
        assert!(is_pocketbase_mime("application/pdf"));
        assert!(!is_pocketbase_mime("application/x-par2"));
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

    /// Builds a minimal `(Doc)SummaryInformation` stream with one
    /// `NameOfApplication` value of `kind` from the raw property bytes.
    fn summary_stream(kind: u32, value: &[u8]) -> Vec<u8> {
        let string_len = if kind == SUMMARY_TYPE_STRING_WIDE {
            value.len() / 2
        } else {
            value.len()
        } as u32;
        let mut value_buf = Vec::with_capacity(8 + value.len());
        value_buf.extend_from_slice(&kind.to_le_bytes());
        value_buf.extend_from_slice(&string_len.to_le_bytes());
        value_buf.extend_from_slice(value);

        let section_len = 8 + 8 + value_buf.len();
        let mut section = Vec::with_capacity(section_len);
        section.extend_from_slice(&(section_len as u32).to_le_bytes());
        section.extend_from_slice(&1u32.to_le_bytes());
        section.extend_from_slice(&SUMMARY_PROPERTY_NAME_OF_APPLICATION.to_le_bytes());
        section.extend_from_slice(&16u32.to_le_bytes()); // property offset
        section.extend_from_slice(&value_buf);

        let mut stream = vec![0u8; SUMMARY_SECTION_DECL_OFFSET + 20];
        stream[44..48].copy_from_slice(&48u32.to_le_bytes());
        stream.extend_from_slice(&section);
        stream
    }

    fn ascii_summary_stream(app: &str) -> Vec<u8> {
        let mut value = app.as_bytes().to_vec();
        value.push(0);
        summary_stream(SUMMARY_TYPE_STRING_ASCII, &value)
    }

    fn wide_summary_stream(app: &str) -> Vec<u8> {
        let mut value: Vec<u8> = app.encode_utf16().flat_map(u16::to_le_bytes).collect();
        value.extend_from_slice(&[0, 0]);
        summary_stream(SUMMARY_TYPE_STRING_WIDE, &value)
    }

    #[test]
    fn ole_summary_name_of_application_parses_ascii_and_wide_values() {
        assert_eq!(
            ole_summary_app_name(&ascii_summary_stream("Microsoft Excel 16.0")),
            b"Microsoft Excel 16.0"
        );
        // The wide (VT_LPWSTR) branch keeps only the low byte of each unit.
        assert_eq!(
            ole_summary_app_name(&wide_summary_stream("Microsoft Word")),
            b"Microsoft Word"
        );
        // Malformed layouts yield no value instead of panicking.
        assert!(ole_summary_app_name(&[]).is_empty());
        assert!(
            ole_summary_app_name(&summary_stream(
                SUMMARY_TYPE_STRING_ASCII | SUMMARY_TYPE_VECTOR,
                b"x\0"
            ))
            .is_empty()
        );
        assert!(ole_summary_app_name(&summary_stream(0x02, b"x\0")).is_empty());
    }

    #[test]
    fn ole_application_patterns_match_go_app2type() {
        let cases: &[(&str, OleDocumentType)] = &[
            ("Microsoft Word", OleDocumentType::Doc),
            ("Microsoft Excel", OleDocumentType::Xls),
            ("Microsoft PowerPoint", OleDocumentType::Ppt),
            ("Advanced Installer 19.0", OleDocumentType::Installer),
            ("InstallShield", OleDocumentType::Installer),
            ("Microsoft Patch Compiler", OleDocumentType::Installer),
            ("NAnt", OleDocumentType::Installer),
            ("Windows Installer", OleDocumentType::Installer),
            // Case-insensitive substring matching, like Go's strcasestr.
            ("microsoft excel for mac", OleDocumentType::Xls),
            ("unknown application", OleDocumentType::Generic),
        ];
        for (app, expected) in cases {
            let detected = ole_lookup_pattern(app.as_bytes(), &OLE_APPLICATION_PATTERNS);
            match expected {
                OleDocumentType::Generic => assert_eq!(detected, None, "{app}"),
                expected => assert_eq!(detected, Some(*expected), "{app}"),
            }
        }
        // Parsed property bytes reach the same table.
        let stream = ascii_summary_stream("Windows Installer");
        assert_eq!(
            ole_lookup_pattern(&ole_summary_app_name(&stream), &OLE_APPLICATION_PATTERNS),
            Some(OleDocumentType::Installer)
        );
    }

    #[test]
    fn ole_stream_name_patterns_match_go_name2type() {
        let cases: &[(&[u8], Option<OleDocumentType>)] = &[
            (b"DigitalSignature", Some(OleDocumentType::Installer)),
            (b"Book", Some(OleDocumentType::Xls)),
            (b"my workbook copy", Some(OleDocumentType::Xls)),
            (b"wOrDdOcUmEnT", Some(OleDocumentType::Doc)),
            (b"PowerPoint Document", Some(OleDocumentType::Ppt)),
            (b"__properties_version1.0", None),
        ];
        for (name, expected) in cases {
            assert_eq!(
                ole_lookup_pattern(name, &OLE_STREAM_NAME_PATTERNS),
                *expected,
                "{name:?}"
            );
        }
    }

    #[test]
    fn ole_printable_low_bytes_stops_at_nul_and_keeps_printables() {
        assert_eq!(ole_printable_low_bytes(b"A\x01B\0C", 1), b"AB");
        assert_eq!(ole_printable_low_bytes(&[b'W', 0, b'o', 0, 0, 0], 2), b"Wo");
        assert!(ole_printable_low_bytes(&[0, 0], 2).is_empty());
    }
}
