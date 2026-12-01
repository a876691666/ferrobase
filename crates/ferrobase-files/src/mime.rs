//! Mime type detection and PocketBase-compatible serving helpers.
//!
//! PocketBase stores the *detected* content type of an upload (it ignores the
//! client-declared `Content-Type`), stores it in a `<filename>.attrs` sidecar
//! and later uses it to decide between `inline` and `attachment`
//! `Content-Disposition` values. The helpers in this module reproduce that
//! behavior without performing any HTTP work:
//!
//! - [`detect_content_type`] replays the `mimetype v1.4.16` signature tree:
//!   every binary, container, XML, JSON and text signature is hand-ported from
//!   the Go source, so a magic prefix that only one library accepts can no
//!   longer make the stored type diverge, then falls back to
//!   `application/octet-stream`;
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
/// - every binary signature is a direct port of `mimetype v1.4.16`'s
///   `internal/magic` detectors, evaluated in the exact order of `tree.go`'s
///   root node (and of each container's children), so both *which* formats are
///   recognized and *which* type wins for ambiguous prefixes match Go;
/// - the ZIP container and its Office/ODF/EPUB/APK/JAR/KMZ/Visio children,
///   Ogg audio/video, animated PNG, the ELF/shapefile/font children, the
///   MP4/FTYP family, Matroska, AR/Debian and the OLE2 compound-file subtypes
///   (installer, Outlook message, Publisher, Word, Excel, PowerPoint) keep
///   their parent/child structure;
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
/// - [`detect_extension`] still uses `infer`'s extension labels, so an
///   extensionless upload of a PocketBase-only container (`.jar`, `.apk`,
///   `.ott`, animated PNG) can keep a generic `.zip`/`.png` extension. The
///   *stored content type* no longer depends on `infer`.
pub fn detect_content_type(bytes: &[u8]) -> String {
    let prefix = sniff(bytes);
    if let Some(mime) = pocketbase_binary_content_type(prefix) {
        return mime.to_string();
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

/// Ported `mimetype` root detectors, in `tree.go` order.
///
/// The order matters: Go returns the first root child whose detector matches
/// and then descends into its children, so an earlier, broader signature wins
/// over a later, more specific one. Every detector below is a direct port of
/// `internal/magic/*.go` at v1.4.16.
fn pocketbase_binary_content_type(bytes: &[u8]) -> Option<&'static str> {
    if bytes.is_empty() {
        return None;
    }
    if bytes.starts_with(b"/* XPM */") {
        return Some("image/x-xpixmap");
    }
    if bytes.starts_with(&[0x37, 0x7A, 0xBC, 0xAF, 0x27, 0x1C]) {
        return Some("application/x-7z-compressed");
    }
    if is_zip_archive(bytes) {
        return Some(zip_content_type(bytes));
    }
    if is_pdf(bytes) {
        return Some("application/pdf");
    }
    if bytes.starts_with(b"%FDF") {
        return Some("application/vnd.fdf");
    }
    if is_ole(bytes) {
        return Some(ole_content_type(bytes));
    }
    if bytes.starts_with(b"%!PS-Adobe-") {
        return Some("application/postscript");
    }
    if bytes.starts_with(b"8BPS") {
        return Some("image/vnd.adobe.photoshop");
    }
    if is_p7s(bytes) {
        return Some("application/pkcs7-signature");
    }
    if bytes.starts_with(b"OggS\x00") {
        return Some(ogg_content_type(bytes));
    }
    if bytes.starts_with(PNG_SIGNATURE) {
        return Some(if is_apng(bytes) {
            "image/apng"
        } else {
            "image/png"
        });
    }
    if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        return Some("image/jpeg");
    }
    if is_jxl(bytes) {
        return Some("image/jxl");
    }
    if is_jpeg2k(bytes, b"jp2 ") {
        return Some("image/jp2");
    }
    if is_jpeg2k(bytes, b"jpx ") {
        return Some("image/jpx");
    }
    if is_jpeg2k(bytes, b"jpm ") {
        return Some("image/jpm");
    }
    if bytes.starts_with(&[
        0x00, 0x00, 0x00, 0x0C, 0x4A, 0x58, 0x53, 0x20, 0x0D, 0x0A, 0x87, 0x0A,
    ]) {
        return Some("image/jxs");
    }
    if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        return Some("image/gif");
    }
    if is_iff(bytes, b"RIFF", b"WEBP") {
        return Some("image/webp");
    }
    if bytes.len() > 1 && bytes[0] == 0x4D && bytes[1] == 0x5A {
        return Some("application/vnd.microsoft.portable-executable");
    }
    if bytes.starts_with(&[0x7F, 0x45, 0x4C, 0x46]) {
        return Some(elf_content_type(bytes));
    }
    if bytes.starts_with(b"!<arch>") {
        return Some(if starts_at(bytes, 8, b"debian-binary") {
            "application/vnd.debian.binary-package"
        } else {
            "application/x-archive"
        });
    }
    if is_tar(bytes) {
        return Some("application/x-tar");
    }
    if bytes.starts_with(b"xar!") {
        return Some("application/x-xar");
    }
    if bytes.starts_with(&[0x42, 0x5A, 0x68]) {
        return Some("application/x-bzip2");
    }
    if bytes.starts_with(&[
        0x53, 0x49, 0x4D, 0x50, 0x4C, 0x45, 0x20, 0x20, 0x3D, 0x20, 0x20, 0x20, 0x20, 0x20, 0x20,
        0x20, 0x20, 0x20, 0x20, 0x20, 0x20, 0x20, 0x20, 0x20, 0x20, 0x20, 0x20, 0x20, 0x20, 0x54,
    ]) {
        return Some("application/fits");
    }
    if bytes.starts_with(&[0x49, 0x49, 0x2A, 0x00]) || bytes.starts_with(&[0x4D, 0x4D, 0x00, 0x2A])
    {
        return Some("image/tiff");
    }
    if is_bmp(bytes) {
        return Some("image/bmp");
    }
    if is_lotus(bytes) {
        return Some("application/vnd.lotus-1-2-3");
    }
    if bytes.starts_with(&[0x00, 0x00, 0x01, 0x00]) || bytes.starts_with(&[0x00, 0x00, 0x02, 0x00])
    {
        return Some("image/x-icon");
    }
    if bytes.starts_with(&[0x66, 0x4C, 0x61, 0x43, 0x00, 0x00, 0x00, 0x22]) {
        return Some("audio/flac");
    }
    if bytes.starts_with(b"MThd") {
        return Some("audio/midi");
    }
    if bytes.starts_with(&[
        0x4D, 0x41, 0x43, 0x20, 0x96, 0x0F, 0x00, 0x00, 0x34, 0x00, 0x00, 0x00, 0x18, 0x00, 0x00,
        0x00, 0x90, 0xE3,
    ]) {
        return Some("audio/ape");
    }
    if bytes.starts_with(b"MPCK") {
        return Some("audio/musepack");
    }
    if bytes.starts_with(b"#!AMR") {
        return Some("audio/amr");
    }
    if is_iff(bytes, b"RIFF", b"WAVE") {
        return Some("audio/wav");
    }
    if is_iff(bytes, b"FORM", b"AIFF") {
        return Some("audio/aiff");
    }
    if bytes.starts_with(&[0x2E, 0x73, 0x6E, 0x64]) {
        return Some("audio/basic");
    }
    if bytes.len() > 3
        && bytes.starts_with(&[0x00, 0x00, 0x01])
        && (0xB0..=0xBF).contains(&bytes[3])
    {
        return Some("video/mpeg");
    }
    if is_quicktime(bytes) {
        return Some("video/quicktime");
    }
    if is_mp4(bytes) {
        return Some(mp4_content_type(bytes));
    }
    if is_matroska(bytes, b"webm") {
        return Some("video/webm");
    }
    if bytes.len() > 16
        && bytes.starts_with(b"RIFF")
        && bytes.get(8..16) == Some(b"AVI LIST".as_slice())
    {
        return Some("video/x-msvideo");
    }
    if bytes.starts_with(&[0x46, 0x4C, 0x56, 0x01]) {
        return Some("video/x-flv");
    }
    if is_matroska(bytes, b"matroska") {
        return Some("video/matroska");
    }
    if bytes.starts_with(&[
        0x30, 0x26, 0xB2, 0x75, 0x8E, 0x66, 0xCF, 0x11, 0xA6, 0xD9, 0x00, 0xAA, 0x00, 0x62, 0xCE,
        0x6C,
    ]) {
        return Some("video/x-ms-asf");
    }
    if bytes.len() > 1 && bytes[0] == 0xFF && matches!(bytes[1], 0xF1 | 0xF9) {
        return Some("audio/aac");
    }
    if bytes.starts_with(b"Creative Voice File") {
        return Some("audio/x-unknown");
    }
    if bytes.starts_with(b"#EXTM3U\n") || bytes.starts_with(b"#EXTM3U\r\n") {
        return Some("application/vnd.apple.mpegurl");
    }
    if bytes.starts_with(&[0x2E, 0x52, 0x4D, 0x46]) {
        return Some("application/vnd.rn-realmedia-vbr");
    }
    if bytes.starts_with(&[0x1F, 0x8B]) {
        return Some("application/gzip");
    }
    if is_java_class(bytes) {
        return Some("application/x-java-applet");
    }
    if bytes.starts_with(b"CWS") || bytes.starts_with(b"FWS") || bytes.starts_with(b"ZWS") {
        return Some("application/x-shockwave-flash");
    }
    if is_crx(bytes) {
        return Some("application/x-chrome-extension");
    }
    if is_ttf(bytes) {
        return Some("font/ttf");
    }
    if bytes.starts_with(b"wOFF") {
        return Some("font/woff");
    }
    if bytes.starts_with(b"wOF2") {
        return Some("font/woff2");
    }
    if is_otf(bytes) {
        return Some("font/otf");
    }
    if is_ttc(bytes) {
        return Some("font/collection");
    }
    if is_eot(bytes) {
        return Some("application/vnd.ms-fontobject");
    }
    if bytes.starts_with(&[0x00, 0x61, 0x73, 0x6D]) {
        return Some("application/wasm");
    }
    if bytes.starts_with(&[0x00, 0x00, 0x27, 0x0A]) {
        return Some(if is_shp(bytes) {
            "application/vnd.shp"
        } else {
            "application/vnd.shx"
        });
    }
    if is_dbf(bytes) {
        return Some("application/x-dbf");
    }
    if bytes.len() > 131 && starts_at(bytes, 128, b"DICM") {
        return Some("application/dicom");
    }
    if bytes.starts_with(b"Rar!\x1A\x07\x00") || bytes.starts_with(b"Rar!\x1A\x07\x01\x00") {
        return Some("application/vnd.rar");
    }
    if is_djvu(bytes) {
        return Some("image/vnd.djvu");
    }
    if starts_at(bytes, 60, b"BOOKMOBI") {
        return Some("application/x-mobipocket-ebook");
    }
    if bytes.starts_with(b"ITOLITLS") {
        return Some("application/x-ms-reader");
    }
    if bytes.starts_with(&[0x42, 0x50, 0x47, 0xFB]) {
        return Some("image/bpg");
    }
    if bytes.starts_with(&[0xD9, 0xD9, 0xF7]) {
        return Some("application/cbor");
    }
    if bytes.starts_with(&[
        0x53, 0x51, 0x4C, 0x69, 0x74, 0x65, 0x20, 0x66, 0x6F, 0x72, 0x6D, 0x61, 0x74, 0x20, 0x33,
        0x00,
    ]) {
        return Some("application/vnd.sqlite3");
    }
    if is_dwg(bytes) {
        return Some("image/vnd.dwg");
    }
    if bytes.starts_with(&[0x4E, 0x45, 0x53, 0x1A]) {
        return Some("application/vnd.nintendo.snes.rom");
    }
    if bytes.starts_with(&[0x4C, 0x00, 0x00, 0x00, 0x01, 0x14, 0x02, 0x00]) {
        return Some("application/x-ms-shortcut");
    }
    if is_macho(bytes) {
        return Some("application/x-mach-binary");
    }
    if is_iff(bytes, b"RIFF", b"QLCM") {
        return Some("audio/qcelp");
    }
    if bytes.starts_with(b"icns") {
        return Some("image/x-icns");
    }
    if bytes.starts_with(b"#?RADIANCE\n") {
        return Some("image/vnd.radiance");
    }
    if is_marc(bytes) {
        return Some("application/marc");
    }
    if starts_at(bytes, 4, b"Standard Jet DB") || starts_at(bytes, 4, b"Standard ACE DB") {
        return Some("application/x-msaccess");
    }
    if is_zstd(bytes) {
        return Some("application/zstd");
    }
    if bytes.starts_with(b"MSCF\x00\x00\x00\x00") {
        return Some("application/vnd.ms-cab-compressed");
    }
    if bytes.starts_with(&[0xED, 0xAB, 0xEE, 0xDB]) || bytes.starts_with(b"drpm") {
        return Some("application/x-rpm");
    }
    if bytes.starts_with(&[0xFD, 0x37, 0x7A, 0x58, 0x5A, 0x00]) {
        return Some("application/x-xz");
    }
    if bytes.starts_with(b"LZIP") {
        return Some("application/lzip");
    }
    if bytes.starts_with(b"d8:announce") {
        return Some("application/x-bittorrent");
    }
    if is_cpio(bytes) {
        return Some("application/x-cpio");
    }
    if is_tzif(bytes) {
        return Some("application/tzif");
    }
    if bytes.starts_with(b"gimp xcf") {
        return Some("image/x-xcf");
    }
    if starts_at(bytes, 20, b"GPAT") {
        return Some("image/x-gimp-pat");
    }
    if starts_at(bytes, 20, b"GIMP") {
        return Some("image/x-gimp-gbr");
    }
    if bytes.starts_with(b"glTF\x02\x00\x00\x00") || bytes.starts_with(b"glTF\x01\x00\x00\x00") {
        return Some("model/gltf-binary");
    }
    if is_installshield_cab(bytes) {
        return Some("application/x-installshield");
    }
    if bytes.starts_with(&[0x49, 0x49, 0xBC, 0x01]) {
        return Some("image/jxr");
    }
    if bytes.starts_with(b"PAR1") {
        return Some("application/vnd.apache.parquet");
    }
    if bytes.starts_with(&[
        0xE4, 0x52, 0x5C, 0x7B, 0x8C, 0xD8, 0xA7, 0x4D, 0xAE, 0xB1, 0x53, 0x78, 0xD0, 0x29, 0x96,
        0xD3,
    ]) {
        return Some("application/onenote");
    }
    if bytes.starts_with(b"ITSF\x03\x00\x00\x00\x60\x00\x00\x00") {
        return Some("application/vnd.ms-htmlhelp");
    }
    if is_wpd(bytes) {
        return Some("application/vnd.wordperfect");
    }
    if is_dxf(bytes) {
        return Some("image/vnd.dxf");
    }
    if is_grib(bytes) {
        return Some("application/grib");
    }
    if is_zlib(bytes) {
        return Some("application/zlib");
    }
    if bytes.starts_with(b"HSP\x01\x9b\x00") {
        return Some("application/x-os2-inf");
    }
    if bytes.starts_with(b"HSP\x10\x9b\x00") {
        return Some("application/x-os2-hlp");
    }
    if is_framemaker(bytes) {
        return Some("application/vnd.framemaker");
    }
    if is_bufr(bytes) {
        return Some("application/bufr");
    }
    if is_pyc(bytes) {
        return Some("application/x-bytecode.python");
    }
    if is_pcap(bytes) {
        return Some("application/vnd.tcpdump.pcap");
    }
    if is_mp3(bytes) {
        return Some("audio/mpeg");
    }
    None
}

/// Ported `magic.PDF`: the header may be preceded by arbitrary bytes, but Go
/// only searches the first 1024 bytes for `%PDF-`.
fn is_pdf(bytes: &[u8]) -> bool {
    let window = &bytes[..bytes.len().min(1024)];
    find_subslice(window, b"%PDF-").is_some()
}

/// Ported `magic.P7s` (PEM or the DER SignedData object identifier).
fn is_p7s(bytes: &[u8]) -> bool {
    if bytes.starts_with(b"-----BEGIN PKCS7") {
        return true;
    }
    if bytes.len() < 20 {
        return false;
    }
    const SIGNED_DATA: &[u8] = &[0x06, 0x09, 0x2A, 0x86, 0x48, 0x86, 0xF7, 0x0D, 0x01, 0x07];
    for index in 0..5 {
        let header = [0x30, 0x80 + index as u8];
        if bytes.starts_with(&header) && bytes[index + 2..].starts_with(SIGNED_DATA) {
            return true;
        }
    }
    false
}

/// Ported `magic.Jxl`.
fn is_jxl(bytes: &[u8]) -> bool {
    bytes.starts_with(&[0xFF, 0x0A])
        || bytes.starts_with(&[
            0x00, 0x00, 0x00, 0x0C, 0x4A, 0x58, 0x4C, 0x20, 0x0D, 0x0A, 0x87, 0x0A,
        ])
}

/// Ported `magic.jpeg2k` (shared by JP2/JPX/JPM).
fn is_jpeg2k(bytes: &[u8], signature: &[u8]) -> bool {
    bytes.len() >= 24
        && (bytes.get(4..8) == Some(b"jP  ".as_slice())
            || bytes.get(4..8) == Some(b"jP2 ".as_slice()))
        && bytes.get(20..24) == Some(signature)
}

/// Ported `magic.iff`.
fn is_iff(bytes: &[u8], container: &[u8], format: &[u8]) -> bool {
    bytes.len() > 12 && bytes.starts_with(container) && bytes.get(8..12) == Some(format)
}

/// Ported `magic.elfType` children of the ELF node.
fn elf_content_type(bytes: &[u8]) -> &'static str {
    if elf_type(bytes, 0x01) {
        "application/x-object"
    } else if elf_type(bytes, 0x02) {
        "application/x-executable"
    } else if elf_type(bytes, 0x03) {
        "application/x-sharedlib"
    } else if elf_type(bytes, 0x04) {
        "application/x-coredump"
    } else {
        "application/x-elf"
    }
}

fn elf_type(bytes: &[u8], wanted: u8) -> bool {
    bytes.len() > 17
        && ((bytes[16] == wanted && bytes[17] == 0x00)
            || (bytes[16] == 0x00 && bytes[17] == wanted))
}

/// Ported `magic.Tar` (octal size field plus both checksum variants).
fn is_tar(bytes: &[u8]) -> bool {
    if bytes.len() < 512 {
        return false;
    }
    let header = &bytes[..512];
    if find_subslice(&header[..100], b"/gpkg-1\x00").is_some() {
        return false;
    }
    let recorded = tar_parse_octal(&header[148..156]);
    if recorded == -1 {
        return false;
    }
    let (unsigned, signed) = tar_checksum(header);
    recorded == unsigned || recorded == signed
}

fn tar_parse_octal(value: &[u8]) -> i64 {
    let mut start = 0;
    while start < value.len() && matches!(value[start], b' ' | 0) {
        start += 1;
    }
    let mut end = value.len();
    while end > start && matches!(value[end - 1], b' ' | 0) {
        end -= 1;
    }
    let trimmed = &value[start..end];
    if trimmed.is_empty() {
        return -1;
    }
    let mut total = 0i64;
    for byte in trimmed {
        if *byte == 0 {
            break;
        }
        if !(b'0'..=b'7').contains(byte) {
            return -1;
        }
        total = (total << 3) | i64::from(byte - b'0');
    }
    total
}

fn tar_checksum(header: &[u8]) -> (i64, i64) {
    let mut unsigned = 0i64;
    let mut signed = 0i64;
    for (index, byte) in header.iter().enumerate() {
        let byte = if (148..156).contains(&index) {
            b' '
        } else {
            *byte
        };
        unsigned += i64::from(byte);
        signed += i64::from(byte as i8);
    }
    (unsigned, signed)
}

/// Ported `magic.Bmp`.
fn is_bmp(bytes: &[u8]) -> bool {
    if bytes.len() < 18 || !bytes.starts_with(b"BM") {
        return false;
    }
    let format = read_u32_le(bytes, 14).unwrap_or_default();
    [48, 24, 16, 64, 52, 56, 40, 124, 108].contains(&format)
}

/// Ported `magic.Lotus123`.
fn is_lotus(bytes: &[u8]) -> bool {
    if bytes.len() <= 20 {
        return false;
    }
    let version = read_u32_be(bytes, 0).unwrap_or_default();
    if version == 0x0000_0200 {
        return bytes[6] != 0 && bytes[7] == 0;
    }
    version == 0x0000_1A00 && bytes[20] > 0 && bytes[20] < 32
}

/// Ported `magic.QuickTime` (atom layout plus `ftypqt  `/`ftypmoov`).
fn is_quicktime(bytes: &[u8]) -> bool {
    if bytes.len() < 12 {
        return false;
    }
    if bytes.get(4..12) == Some(b"ftypqt  ".as_slice())
        || bytes.get(4..12) == Some(b"ftypmoov".as_slice())
    {
        return bytes[0] == 0x00;
    }
    for atom in [
        b"moov\x00",
        b"mdat\x00",
        b"free\x00",
        b"skip\x00",
        b"pnot\x00",
    ] {
        if bytes.get(4..9) == Some(atom.as_slice()) {
            return true;
        }
    }
    bytes.get(..8) == Some(b"\x00\x00\x00\x08wide".as_slice())
}

/// Ported `magic.Mp4`: the `ftyp` box size's high byte must be zero.
fn is_mp4(bytes: &[u8]) -> bool {
    bytes.len() >= 12 && bytes[0] == 0 && bytes.get(4..8) == Some(b"ftyp".as_slice())
}

/// Ported MP4 child order (`ftyp` code points).
fn mp4_content_type(bytes: &[u8]) -> &'static str {
    const AVIF: &[&[u8]] = &[b"avif", b"avis"];
    const THREE_GP: &[&[u8]] = &[
        b"3gp1", b"3gp2", b"3gp3", b"3gp4", b"3gp5", b"3gp6", b"3gp7", b"3gs7", b"3ge6", b"3ge7",
        b"3gg6",
    ];
    const THREE_G2: &[&[u8]] = &[
        b"3g24", b"3g25", b"3g26", b"3g2a", b"3g2b", b"3g2c", b"KDDI",
    ];
    const A_MP4: &[&[u8]] = &[b"F4A ", b"F4B ", b"M4B ", b"M4P ", b"MSNV", b"NDAS"];
    const HEIC: &[&[u8]] = &[b"heic", b"heix"];
    const HEIC_SEQUENCE: &[&[u8]] = &[b"hevc", b"hevx"];
    const HEIF: &[&[u8]] = &[b"mif1", b"heim", b"heis", b"avic"];
    const HEIF_SEQUENCE: &[&[u8]] = &[b"msf1", b"hevm", b"hevs", b"avcs"];
    const MJ2: &[&[u8]] = &[b"mj2s", b"mjp2", b"MFSM", b"MGSV"];
    const DVB: &[&[u8]] = &[
        b"dby1", b"dsms", b"dts1", b"dts2", b"dts3", b"dxo ", b"dmb1", b"dmpf", b"drc1", b"dv1a",
        b"dv1b", b"dv2a", b"dv2b", b"dv3a", b"dv3b", b"dvr1", b"dvt1", b"emsg",
    ];

    let brand = bytes.get(8..12).unwrap_or_default();
    if AVIF.contains(&brand) {
        return "image/avif";
    }
    if THREE_GP.contains(&brand) {
        return "video/3gpp";
    }
    if THREE_G2.contains(&brand) {
        return "video/3gpp2";
    }
    if A_MP4.contains(&brand) {
        return "audio/mp4";
    }
    if brand == b"mqt " {
        return "video/quicktime";
    }
    if brand == b"M4A " {
        return "audio/x-m4a";
    }
    if [b"M4V ".as_slice(), b"M4VH", b"M4VP"].contains(&brand) {
        return "video/x-m4v";
    }
    if HEIC.contains(&brand) {
        return "image/heic";
    }
    if HEIC_SEQUENCE.contains(&brand) {
        return "image/heic-sequence";
    }
    if HEIF.contains(&brand) {
        return "image/heif";
    }
    if HEIF_SEQUENCE.contains(&brand) {
        return "image/heif-sequence";
    }
    if MJ2.contains(&brand) {
        return "video/mj2";
    }
    if DVB.contains(&brand) {
        return "video/vnd.dvb.file";
    }
    "video/mp4"
}

/// Ported `magic.isMatroskaFileTypeMatched`.
fn is_matroska(bytes: &[u8], file_type: &[u8]) -> bool {
    if !bytes.starts_with(&[0x1A, 0x45, 0xDF, 0xA3]) {
        return false;
    }
    let max_index = bytes.len().min(4096);
    let Some(index) = find_subslice(&bytes[..max_index], &[0x42, 0x82]) else {
        return false;
    };
    if index == 0 || bytes.len() <= index + 2 {
        return false;
    }
    let index = index + 2;
    let width = vint_width(bytes[index]);
    if bytes.len() > index + width {
        return bytes[index + width..].starts_with(file_type);
    }
    false
}

fn vint_width(value: u8) -> usize {
    let mut mask = 128u8;
    let mut count = 1;
    while count < 8 && value & mask == 0 {
        mask >>= 1;
        count += 1;
    }
    count
}

/// Ported `magic.Class` / `magic.classOrMachOFat`.
fn is_java_class(bytes: &[u8]) -> bool {
    bytes.len() >= 8 && read_u32_be(bytes, 0) == Some(0xCAFE_BABE) && bytes[7] > 30
}

/// Ported `magic.MachO` (fat binaries plus both 32-bit and 64-bit magics).
fn is_macho(bytes: &[u8]) -> bool {
    if bytes.len() >= 8 && read_u32_be(bytes, 0) == Some(0xCAFE_BABE) && bytes[7] < 0x14 {
        return true;
    }
    if bytes.len() < 4 {
        return false;
    }
    let be = read_u32_be(bytes, 0);
    let le = read_u32_le(bytes, 0);
    [Some(0xFEED_FACE), Some(0xFEED_FACF)]
        .iter()
        .any(|magic| be == *magic || le == *magic)
}

/// Ported `magic.CRX`: a ZIP archive behind the Chrome package header.
fn is_crx(bytes: &[u8]) -> bool {
    const MIN_HEADER_LEN: usize = 16;
    if bytes.len() < MIN_HEADER_LEN || !bytes.starts_with(b"Cr24") {
        return false;
    }
    let public_key_len = read_u32_le(bytes, 8).unwrap_or_default() as u64;
    let signature_len = read_u32_le(bytes, 12).unwrap_or_default() as u64;
    let zip_offset = MIN_HEADER_LEN as u64 + public_key_len + signature_len;
    if zip_offset > bytes.len() as u64 {
        return false;
    }
    is_zip_archive(&bytes[zip_offset as usize..])
}

/// Ported `magic.Ttf` / `hasSFNTTable`.
fn is_ttf(bytes: &[u8]) -> bool {
    if !bytes.starts_with(&[0x00, 0x01, 0x00, 0x00]) || bytes.len() < 16 {
        return false;
    }
    const POSSIBLE_TABLES: [u32; 70] = [
        0x61636E74, 0x616E6B72, 0x61766172, 0x62646174, 0x62686564, 0x626C6F63, 0x62736C6E,
        0x636D6170, 0x63766172, 0x63767420, 0x45425343, 0x66647363, 0x66656174, 0x666D7478,
        0x666F6E64, 0x6670676D, 0x66766172, 0x67617370, 0x67636964, 0x676C7966, 0x67766172,
        0x68646D78, 0x68656164, 0x68686561, 0x686D7478, 0x6876676C, 0x6876706D, 0x6A757374,
        0x6B65726E, 0x6B657278, 0x6C636172, 0x6C6F6361, 0x6C746167, 0x6D617870, 0x6D657461,
        0x6D6F7274, 0x6D6F7278, 0x6E616D65, 0x6F706264, 0x4F532F32, 0x47535542, 0x47504F53,
        0x42415345, 0x4A535446, 0x47444546, 0x4D415448, 0x43424454, 0x43424C43, 0x43464620,
        0x43464632, 0x434F4C52, 0x4350414C, 0x44534947, 0x45424454, 0x45424C43, 0x48564152,
        0x4C545348, 0x4D455247, 0x4D564152, 0x50434C54, 0x706F7374, 0x70726570, 0x73626978,
        0x53544154, 0x53564720, 0x56444D58, 0x76686561, 0x766D7478, 0x564F5247, 0x56564152,
    ];
    let Some(table) = read_u32_be(bytes, 12) else {
        return false;
    };
    POSSIBLE_TABLES.contains(&table)
}

/// Ported `magic.Otf`.
fn is_otf(bytes: &[u8]) -> bool {
    bytes.len() > 48
        && bytes.starts_with(b"OTTO\x00")
        && find_subslice(&bytes[12..48], b"CFF ").is_some()
}

/// Ported `magic.Shx` child `magic.Shp`.
fn is_shp(bytes: &[u8]) -> bool {
    if bytes.len() < 112 {
        return false;
    }
    if read_u32_be(bytes, 0) != Some(9994)
        || read_u32_be(bytes, 4) != Some(0)
        || read_u32_be(bytes, 8) != Some(0)
        || read_u32_be(bytes, 12) != Some(0)
        || read_u32_be(bytes, 16) != Some(0)
        || read_u32_be(bytes, 20) != Some(0)
        || read_u32_le(bytes, 28) != Some(1000)
    {
        return false;
    }
    const SHAPE_TYPES: [u32; 14] = [0, 1, 3, 5, 8, 11, 13, 15, 18, 21, 23, 25, 28, 31];
    read_u32_le(bytes, 108).is_some_and(|kind| SHAPE_TYPES.contains(&kind))
}

/// Ported `magic.Dbf`.
fn is_dbf(bytes: &[u8]) -> bool {
    if bytes.len() < 68 {
        return false;
    }
    if bytes[2] == 0 || bytes[2] > 12 || bytes[3] == 0 || bytes[3] > 31 {
        return false;
    }
    if bytes[12] != 0 || bytes[13] != 0 || bytes[30] != 0 || bytes[31] != 0 {
        return false;
    }
    if bytes[28] > 0x01 {
        return false;
    }
    const DBF_TYPES: [u8; 22] = [
        0x02, 0x03, 0x04, 0x05, 0x30, 0x31, 0x32, 0x42, 0x62, 0x7B, 0x82, 0x83, 0x87, 0x8A, 0x8B,
        0x8E, 0xB3, 0xCB, 0xE5, 0xF5, 0xF4, 0xFB,
    ];
    DBF_TYPES.contains(&bytes[0])
}

/// Ported `magic.DjVu`.
fn is_djvu(bytes: &[u8]) -> bool {
    bytes.len() >= 12
        && bytes.starts_with(&[0x41, 0x54, 0x26, 0x54, 0x46, 0x4F, 0x52, 0x4D])
        && [b"DJVM".as_slice(), b"DJVU", b"DJVI", b"THUM"]
            .iter()
            .any(|kind| bytes[12..].starts_with(kind))
}

/// Ported `magic.Dwg`.
fn is_dwg(bytes: &[u8]) -> bool {
    if bytes.len() < 6 || !bytes.starts_with(b"AC") {
        return false;
    }
    const VERSIONS: [&[u8; 4]; 15] = [
        b"1.40", b"1.50", b"2.10", b"1002", b"1003", b"1004", b"1006", b"1009", b"1012", b"1014",
        b"1015", b"1018", b"1021", b"1024", b"1032",
    ];
    VERSIONS
        .iter()
        .any(|version| bytes.get(2..6) == Some(version.as_slice()))
}

/// Ported `magic.Marc`.
fn is_marc(bytes: &[u8]) -> bool {
    if bytes.len() < 24 || bytes.get(20..24) != Some(b"4500".as_slice()) {
        return false;
    }
    if !bytes[..5].iter().all(u8::is_ascii_digit) {
        return false;
    }
    find_subslice(&bytes[..bytes.len().min(2048)], &[0x1E]).is_some()
}

/// Ported `magic.Zstd`.
fn is_zstd(bytes: &[u8]) -> bool {
    let Some(signature) = read_u32_le(bytes, 0) else {
        return false;
    };
    (0xFD2F_B522..=0xFD2F_B528).contains(&signature)
        || (0x184D_2A50..=0x184D_2A5F).contains(&signature)
}

/// Ported `magic.Cpio`.
fn is_cpio(bytes: &[u8]) -> bool {
    if bytes.len() < 6 {
        return false;
    }
    read_u16_le(bytes, 0) == Some(0o70707)
        || bytes.starts_with(b"070707")
        || bytes.starts_with(b"070701")
        || bytes.starts_with(b"070702")
}

/// Ported `magic.TzIf`.
fn is_tzif(bytes: &[u8]) -> bool {
    bytes.len() >= 44
        && bytes.starts_with(b"TZif")
        && read_u32_be(bytes, 36) != Some(0)
        && matches!(bytes[4], 0x00 | 0x32 | 0x33)
}

/// Ported `magic.InstallShieldCab`.
fn is_installshield_cab(bytes: &[u8]) -> bool {
    bytes.len() > 7 && bytes.starts_with(b"ISc(") && bytes[6] == 0 && matches!(bytes[7], 1 | 2 | 4)
}

/// Ported `magic.WPD`.
fn is_wpd(bytes: &[u8]) -> bool {
    bytes.len() >= 10 && bytes.starts_with(b"\xFFWPC") && bytes[8] == 1 && bytes[9] == 10
}

/// Ported `magic.DXF` (ASCII variants only, like Go).
fn is_dxf(bytes: &[u8]) -> bool {
    bytes.starts_with(b"  0\x0ASECTION\x0A")
        || bytes.starts_with(b"  0\x0D\x0ASECTION\x0D\x0A")
        || bytes.starts_with(b"0\x0ASECTION\x0A")
        || bytes.starts_with(b"0\x0D\x0ASECTION\x0D\x0A")
}

/// Ported `magic.GRIB`.
fn is_grib(bytes: &[u8]) -> bool {
    bytes.len() > 7 && bytes.starts_with(b"GRIB") && matches!(bytes[7], 1 | 2)
}

/// Ported `magic.Pyc` (CPython's historic magic numbers plus PyPy's).
fn is_pyc(bytes: &[u8]) -> bool {
    if bytes.len() < 8 {
        return false;
    }
    const PYC_MAGIC: [u32; 89] = [
        0x0209_9900,
        0x0309_9900,
        0x892E_0D0A,
        0x0417_0D0A,
        0x994E_0D0A,
        0xFCC4_0D0A,
        0xFDC4_0D0A,
        0x87C6_0D0A,
        0x88C6_0D0A,
        0x2AEB_0D0A,
        0x2BEB_0D0A,
        0x2DED_0D0A,
        0x2EED_0D0A,
        0x3BF2_0D0A,
        0x3CF2_0D0A,
        0x45F2_0D0A,
        0x59F2_0D0A,
        0x63F2_0D0A,
        0x6DF2_0D0A,
        0x6EF2_0D0A,
        0x77F2_0D0A,
        0x81F2_0D0A,
        0x8BF2_0D0A,
        0x8CF2_0D0A,
        0x95F2_0D0A,
        0x9FF2_0D0A,
        0xA9F2_0D0A,
        0xB3F2_0D0A,
        0xB4F2_0D0A,
        0xC7F2_0D0A,
        0xD1F2_0D0A,
        0xD2F2_0D0A,
        0xDBF2_0D0A,
        0xE5F2_0D0A,
        0xEFF2_0D0A,
        0xF9F2_0D0A,
        0x03F3_0D0A,
        0x04F3_0D0A,
        0x0AF3_0D0A,
        0xB80B_0D0A,
        0xC20B_0D0A,
        0xCC0B_0D0A,
        0xD60B_0D0A,
        0xE00B_0D0A,
        0xEA0B_0D0A,
        0xF40B_0D0A,
        0xF50B_0D0A,
        0xFF0B_0D0A,
        0x090C_0D0A,
        0x130C_0D0A,
        0x1D0C_0D0A,
        0x1F0C_0D0A,
        0x270C_0D0A,
        0x3B0C_0D0A,
        0x450C_0D0A,
        0x4F0C_0D0A,
        0x580C_0D0A,
        0x620C_0D0A,
        0x6C0C_0D0A,
        0x760C_0D0A,
        0x800C_0D0A,
        0x8A0C_0D0A,
        0x940C_0D0A,
        0x9E0C_0D0A,
        0xB20C_0D0A,
        0xBC0C_0D0A,
        0xC60C_0D0A,
        0xD00C_0D0A,
        0xDA0C_0D0A,
        0xE40C_0D0A,
        0xEE0C_0D0A,
        0xF80C_0D0A,
        0x020D_0D0A,
        0x0C0D_0D0A,
        0x160D_0D0A,
        0x170D_0D0A,
        0x200D_0D0A,
        0x210D_0D0A,
        0x2A0D_0D0A,
        0x2B0D_0D0A,
        0x2C0D_0D0A,
        0x2D0D_0D0A,
        0x2F0D_0D0A,
        0x300D_0D0A,
        0x310D_0D0A,
        0x320D_0D0A,
        0x330D_0D0A,
        0x3E0D_0D0A,
        0x3F0D_0D0A,
    ];
    if PYC_MAGIC.contains(&read_u32_be(bytes, 0).unwrap_or_default()) {
        return true;
    }
    if bytes[2] == 0x0D && bytes[3] == 0x0A {
        if read_u32_le(bytes, 4).unwrap_or_default() > 3 {
            return false;
        }
        if bytes[1] == 0x0D || bytes[1] == 0x0E {
            return true;
        }
        return matches!(read_u16_le(bytes, 0), Some(240 | 256 | 336 | 384 | 416));
    }
    false
}

/// Ported `magic.Pcap` (microsecond and nanosecond, both byte orders).
fn is_pcap(bytes: &[u8]) -> bool {
    if bytes.len() < 4 {
        return false;
    }
    let be = read_u32_be(bytes, 0);
    let le = read_u32_le(bytes, 0);
    [Some(0xA1B2_C3D4), Some(0xA1B2_3C4D)]
        .iter()
        .any(|magic| be == *magic || le == *magic)
}

/// Ported `magic.FrameMaker`.
fn is_framemaker(bytes: &[u8]) -> bool {
    let header = bytes.starts_with(b"<MakerFile")
        || bytes.starts_with(b"<MakerDictionary")
        || ascii_prefix_ci(bytes, b"<BOOKFILE");
    header && find_subslice(&bytes[..bytes.len().min(512)], &[0x00]).is_some()
}

/// Ported `magic.BUFR`.
fn is_bufr(bytes: &[u8]) -> bool {
    bytes.len() > 7 && bytes.starts_with(b"BUFR") && matches!(bytes[7], 0x03 | 0x04)
}

/// Ported `magic.Zlib`: `x` plus a valid big-endian header, excluding text.
fn is_zlib(bytes: &[u8]) -> bool {
    bytes.len() > 1
        && bytes[0] == b'x'
        && read_u16_be(bytes, 0).is_some_and(|header| header % 31 == 0)
        && !mimetype_text(bytes)
}

/// Ported `magic.MP3` (ID3v2 tag or a validated Layer III frame).
fn is_mp3(bytes: &[u8]) -> bool {
    if bytes.len() < 3 {
        return false;
    }
    if is_id3v2(bytes) {
        return true;
    }
    let header = u16::from_be_bytes([bytes[0], bytes[1]]) & 0xFFFE;
    if matches!(header, 0xFFFA | 0xFFF2 | 0xFFE2 | 0xFFFC | 0xFFF4 | 0xFFF5) {
        return true;
    }
    if bytes.starts_with(b"MO3") {
        return false;
    }
    if bytes.starts_with(&[0x00, 0x00, 0x01, 0x40, 0x00, 0x00, 0x00, 0x03, 0x00, 0x00]) {
        return false;
    }
    extract_mp3_frame(bytes).1 > 0
}

/// Ported `magic.id3v2`.
fn is_id3v2(bytes: &[u8]) -> bool {
    if bytes.len() < 10 || !bytes.starts_with(b"ID3") {
        return false;
    }
    if !(2..=4).contains(&bytes[3]) || bytes[4] != 0 {
        return false;
    }
    if bytes[5] & 0x0F != 0 {
        return false;
    }
    if bytes[6..10].iter().any(|byte| byte & 0x80 != 0) {
        return false;
    }
    let size = (u32::from(bytes[6]) << 21)
        | (u32::from(bytes[7]) << 14)
        | (u32::from(bytes[8]) << 7)
        | u32::from(bytes[9]);
    size > 0
}

const MP3_HEADER_SIZE: usize = 4;

/// Ported `mp3.header`.
#[derive(Clone, Copy)]
struct Mp3Header([u8; MP3_HEADER_SIZE]);

impl Mp3Header {
    fn is_free_format(self) -> bool {
        self.0[2] & 0xF0 == 0
    }
    fn is_mpeg1(self) -> bool {
        self.0[1] & 0x8 != 0
    }
    fn is_mpeg25(self) -> bool {
        self.0[1] & 0x10 == 0
    }
    fn raw_layer(self) -> u8 {
        self.0[1] >> 1 & 3
    }
    fn raw_bitrate(self) -> u8 {
        self.0[2] >> 4
    }
    fn raw_sample_rate(self) -> u8 {
        self.0[2] >> 2 & 3
    }
    fn raw_emphasis(self) -> u8 {
        self.0[3] & 0b11
    }
    fn is_frame576(self) -> bool {
        self.0[1] & 14 == 2
    }
    fn padding(self) -> usize {
        if self.0[2] & 0x2 != 0 { 1 } else { 0 }
    }

    fn valid(self) -> bool {
        self.0[0] == 0xFF
            && ((self.0[1] & 0xF0) == 0xF0 || (self.0[1] & 0xFE) == 0xE2)
            && self.raw_layer() == 1
            && self.raw_bitrate() != 15
            && self.raw_sample_rate() != 3
            && self.raw_emphasis() != 2
            && !self.is_free_format()
    }

    fn compatible_with(self, other: Self) -> bool {
        other.valid()
            && (self.0[1] ^ other.0[1]) & 0xFE == 0
            && (self.0[2] ^ other.0[2]) & 0x0C == 0
    }

    fn bitrate_kbps(self) -> i32 {
        const HALF_RATE: [[u8; 15]; 2] = [
            [0, 4, 8, 12, 16, 20, 24, 28, 32, 40, 48, 56, 64, 72, 80],
            [0, 16, 20, 24, 28, 32, 40, 48, 56, 64, 80, 96, 112, 128, 160],
        ];
        let mpeg1 = usize::from(self.is_mpeg1());
        2 * i32::from(HALF_RATE[mpeg1][usize::from(self.raw_bitrate())])
    }

    fn sample_rate_hz(self) -> i32 {
        let mut base = [44100, 48000, 32000][usize::from(self.raw_sample_rate())];
        if !self.is_mpeg1() {
            base >>= 1;
        }
        if self.is_mpeg25() {
            base >>= 1;
        }
        base
    }

    fn frame_samples(self) -> i32 {
        if self.is_frame576() { 576 } else { 1152 }
    }

    fn frame_bytes(self) -> usize {
        let bitrate = self.bitrate_kbps();
        let sample_rate = self.sample_rate_hz();
        if bitrate == 0 || sample_rate == 0 {
            return 0;
        }
        (self.frame_samples() * bitrate * 125 / sample_rate) as usize
    }
}

/// Ported `mp3.ExtractFrame`.
fn extract_mp3_frame(data: &[u8]) -> (usize, usize) {
    let limit = data.len().min(2048 + MP3_HEADER_SIZE);
    if limit <= MP3_HEADER_SIZE {
        return (0, 0);
    }
    let search_end = limit - MP3_HEADER_SIZE;
    let mut index = 0;
    while index < search_end {
        let Some(found) = data[index..search_end]
            .iter()
            .position(|byte| *byte == 0xFF)
        else {
            break;
        };
        index += found;
        let header = Mp3Header([
            data[index],
            data[index + 1],
            data[index + 2],
            data[index + 3],
        ]);
        if !header.valid() {
            index += 1;
            continue;
        }
        let frame_bytes = header.frame_bytes();
        let frame_and_padding = frame_bytes + header.padding();
        let valid_here = frame_bytes > 0
            && index + frame_and_padding <= data.len()
            && match_mp3_frame(&data[index..]);
        // A buffer that is exactly one frame cannot look ahead for a second
        // header, so the validated header alone is trusted.
        let exact = index == 0 && frame_and_padding == data.len();
        if valid_here || exact {
            return (index, frame_and_padding);
        }
        index += 1;
    }
    (0, 0)
}

/// Ported `mp3.matchFrame`.
fn match_mp3_frame(buf: &[u8]) -> bool {
    const MAX_FRAME_SYNC_MATCHES: usize = 10;
    const MIN_TRUNCATED_SYNC_MATCHES: usize = 2;
    let header = Mp3Header([buf[0], buf[1], buf[2], buf[3]]);
    let mut index = header.frame_bytes() + header.padding();
    for matched in 0..MAX_FRAME_SYNC_MATCHES {
        if index + MP3_HEADER_SIZE > buf.len() {
            return matched >= MIN_TRUNCATED_SYNC_MATCHES;
        }
        let candidate = Mp3Header([buf[index], buf[index + 1], buf[index + 2], buf[index + 3]]);
        if !header.compatible_with(candidate) {
            return false;
        }
        index += candidate.frame_bytes() + candidate.padding();
    }
    true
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
    if read_u16_le(bytes, 8) != Some(0)
        || read_u32_le(bytes, 14) != Some(0)
        || read_u32_le(bytes, 18) != Some(0)
        || read_u32_le(bytes, 22) != Some(0)
        || read_u16_le(bytes, 26) != Some(0)
    {
        return false;
    }
    // Go also reads the extra-field length and advances past the extra field,
    // so a truncated header (or one whose extra length runs off the end) is not
    // treated as a Zipflinger virtual entry.
    let Some(extra_length) = read_u16_le(bytes, 28) else {
        return false;
    };
    let Some(end) = (30usize).checked_add(usize::from(extra_length)) else {
        return false;
    };
    end <= bytes.len()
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

/// The `PowerPoint Document` marker searched from offset 1152.
///
/// This is copied byte-for-byte from `magic.Ppt`'s Go string literal, which is
/// *not* the UTF-16LE encoding: after `t\x00` it continues with ` \x00D`
/// (space, NUL, `D`), i.e. the `\x00` between the space and the `D` is missing.
/// The malformed marker therefore only matches this exact byte sequence and
/// never a proper UTF-16LE `PowerPoint Document` stream. Matching the literal
/// as written (instead of the well-formed encoding) is required: a valid CDF
/// whose directory parsing degrades to generic but that contains a well-formed
/// wide PowerPoint stream is `application/x-ole-storage` in Go, not PowerPoint.
const PPT_WIDE_MARKER: &[u8] =
    b"P\x00o\x00w\x00e\x00r\x00P\x00o\x00i\x00n\x00t\x00 D\x00o\x00c\x00u\x00m\x00e\x00n\x00t";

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
///
/// Go's `readLong` requires every chain sector to have a SAT entry
/// (`int(sid) < c.satLen()`) *before* reading it; a chain that starts at an id
/// beyond the SAT yields no bytes. Checking `fat.len()` here matters when the
/// SAT itself is empty or truncated: without it a mutated header can make the
/// first sector look like a directory/storage that Go never inspects.
fn read_ole_chain(bytes: &[u8], sector_size: usize, fat: &[i32], start: i32) -> Vec<u8> {
    let max_sectors = bytes.len() / sector_size + 1;
    let mut out = Vec::new();
    let mut sector_id = start;
    let mut visited = 0;
    while sector_id >= 0 && (sector_id as usize) < fat.len() && visited <= max_sectors {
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

fn read_u16_be(bytes: &[u8], offset: usize) -> Option<u16> {
    let slice = bytes.get(offset..offset + 2)?;
    Some(u16::from_be_bytes([slice[0], slice[1]]))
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
///
/// The order is load-bearing: `mimetype`'s `text` node lists `svg, html, xml,
/// php, js, lua, perl, python, ruby, json, ndJSON, rtf, srt, tcl, csv, tsv,
/// vCard, iCalendar, warc, vtt, shell, netpbm, netpgm, netppm, netpam, rfc822,
/// gedcom`, so a shell shebang that would also parse as CSV is reported as CSV
/// (the `#!` line is a CSV comment) and a Tcl shebang is checked after SRT but
/// before CSV.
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
    if is_php(prefix) {
        return "text/x-php";
    }
    if shebang_matches(prefix, JS_SHEBANGS) {
        return "text/javascript";
    }
    if shebang_matches(prefix, LUA_SHEBANGS) {
        return "text/x-lua";
    }
    if shebang_matches(prefix, PERL_SHEBANGS) {
        return "text/x-perl";
    }
    if shebang_matches(prefix, PYTHON_SHEBANGS) {
        return "text/x-python";
    }
    if shebang_matches(prefix, RUBY_SHEBANGS) {
        return "text/x-ruby";
    }
    if is_json(prefix) {
        if let Some(subtype) = json_subtype(prefix) {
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
    if shebang_matches(prefix, TCL_SHEBANGS) {
        return "text/x-tcl";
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
    if shebang_matches(prefix, SHELL_SHEBANGS) {
        return "text/x-shellscript";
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
    let mut cursor = MarkupCursor::new(bytes);
    while is_ascii_ws(cursor.peek()) {
        cursor.advance(1);
    }
    // Go skips leading whitespace and any number of leading HTML comments.
    while cursor.skip_a_comment() {}
    if !cursor.s.starts_with(b"<svg") {
        return false;
    }
    loop {
        let (name, value, has_more) = get_an_attribute(&mut cursor);
        if name == b"xmlns" && value == b"http://www.w3.org/2000/svg" {
            return true;
        }
        if !has_more {
            return false;
        }
    }
}

fn svg_with_xml_declaration(bytes: &[u8]) -> bool {
    let mut cursor = MarkupCursor::new(trim_start_ws(bytes));
    if !cursor.s.starts_with(b"<?xml") {
        return false;
    }
    // Go does not advance past `<?xml` here: the first "attribute" it sees is
    // the `<?xml` token itself, then `version`.
    let mut has_version = false;
    loop {
        let (name, _, has_more) = get_an_attribute(&mut cursor);
        if name == b"version" {
            has_version = true;
            break;
        }
        if !has_more {
            break;
        }
    }
    if cursor.s.len() > DETECTION_SNIFF_LEN {
        cursor.s = &cursor.s[..DETECTION_SNIFF_LEN];
    }
    has_version && find_subslice(cursor.s, b"<svg").is_some()
}

/// Ported `magic.JSON`: a byte-level port of `mimetype/internal/json.Parse`.
///
/// `mimetype`'s JSON detectors do not use `encoding/json`: they run a small
/// tolerant parser that reports how many bytes it consumed (`parsed`) and how
/// many it inspected before failing (`inspected`). An input smaller than the
/// 4096-byte read limit is JSON only when the parser consumed every byte; an
/// input cut at the read limit is JSON when the parser inspected every byte
/// (the truncated tail is expected to be invalid). Porting the parser instead
/// of using `serde_json` also keeps the byte semantics: invalid UTF-8 inside a
/// string is not a parse error in Go, so e.g. a CycloneDX document with a
/// mutated high byte still reports `application/vnd.cyclonedx+json`.
fn is_json(bytes: &[u8]) -> bool {
    json_matches(bytes, JsonQueryKind::None, true, true)
}

/// Ported `jsonHelper` + the `json` node's children from `tree.go`.
fn json_subtype(bytes: &[u8]) -> Option<&'static str> {
    if json_matches(bytes, JsonQueryKind::Geo, true, false) {
        return Some("application/geo+json");
    }
    if json_matches(bytes, JsonQueryKind::Har, true, false) {
        return Some("application/json");
    }
    if json_matches(bytes, JsonQueryKind::Gltf, true, false) {
        return Some("model/gltf+json");
    }
    if json_matches(bytes, JsonQueryKind::Cdx, true, false) {
        return Some("application/vnd.cyclonedx+json");
    }
    None
}

/// Ported `jsonHelper`: first run the query parser, then check that it saw the
/// whole input (or the whole read-limit window when the input was truncated).
fn json_matches(bytes: &[u8], kind: JsonQueryKind, want_object: bool, want_array: bool) -> bool {
    let first_non_ws = bytes
        .iter()
        .copied()
        .find(|byte| !is_ascii_ws(*byte))
        .unwrap_or(0);
    let has_target_token =
        (want_object && first_non_ws == b'{') || (want_array && first_non_ws == b'[');
    if !has_target_token {
        return false;
    }

    let parsed = json_parse(kind, bytes);
    if !parsed.query_satisfied {
        return false;
    }

    // `jsonHelper` compares against `limit` (4096): an input shorter than the
    // limit must be fully parsed; an input equal to the limit was cut and only
    // has to be fully inspected.
    if parsed.len < DETECTION_SNIFF_LEN {
        parsed.parsed == parsed.len
    } else {
        parsed.inspected == parsed.len && parsed.len > 0
    }
}

/// The `mimetype/internal/json` query kinds used by the tree.
#[derive(Clone, Copy, PartialEq, Eq)]
enum JsonQueryKind {
    None,
    Geo,
    Har,
    Gltf,
    Cdx,
}

/// One `json.query`: a key path and the raw literal values accepted at it.
struct JsonQuery {
    path: &'static [&'static [u8]],
    values: &'static [&'static [u8]],
}

const GEO_PATH: &[&[u8]] = &[b"type"];
const GEO_VALUES: &[&[u8]] = &[
    b"\"Feature\"",
    b"\"FeatureCollection\"",
    b"\"Point\"",
    b"\"LineString\"",
    b"\"Polygon\"",
    b"\"MultiPoint\"",
    b"\"MultiLineString\"",
    b"\"MultiPolygon\"",
    b"\"GeometryCollection\"",
];
const HAR_VERSION_PATH: &[&[u8]] = &[b"log", b"version"];
const HAR_CREATOR_PATH: &[&[u8]] = &[b"log", b"creator"];
const HAR_ENTRIES_PATH: &[&[u8]] = &[b"log", b"entries"];
const GLTF_PATH: &[&[u8]] = &[b"asset", b"version"];
const GLTF_VALUES: &[&[u8]] = &[b"\"1.0\"", b"\"2.0\""];
const CDX_PATH: &[&[u8]] = &[b"bomFormat"];
const CDX_VALUES: &[&[u8]] = &[b"\"CycloneDX\""];

static GEO_QUERY: [JsonQuery; 1] = [JsonQuery {
    path: GEO_PATH,
    values: GEO_VALUES,
}];
static HAR_QUERIES: [JsonQuery; 3] = [
    JsonQuery {
        path: HAR_VERSION_PATH,
        values: &[],
    },
    JsonQuery {
        path: HAR_CREATOR_PATH,
        values: &[],
    },
    JsonQuery {
        path: HAR_ENTRIES_PATH,
        values: &[],
    },
];
static GLTF_QUERY: [JsonQuery; 1] = [JsonQuery {
    path: GLTF_PATH,
    values: GLTF_VALUES,
}];
static CDX_QUERY: [JsonQuery; 1] = [JsonQuery {
    path: CDX_PATH,
    values: CDX_VALUES,
}];

fn json_queries(kind: JsonQueryKind) -> &'static [JsonQuery] {
    match kind {
        JsonQueryKind::None => &[],
        JsonQueryKind::Geo => &GEO_QUERY,
        JsonQueryKind::Har => &HAR_QUERIES,
        JsonQueryKind::Gltf => &GLTF_QUERY,
        JsonQueryKind::Cdx => &CDX_QUERY,
    }
}

const JSON_TOK_NULL: u16 = 1;
const JSON_TOK_TRUE: u16 = 1 << 1;
const JSON_TOK_FALSE: u16 = 1 << 2;
const JSON_TOK_NUMBER: u16 = 1 << 3;
const JSON_TOK_STRING: u16 = 1 << 4;
const JSON_TOK_ARRAY: u16 = 1 << 5;
const JSON_TOK_OBJECT: u16 = 1 << 6;

/// The parser result `mimetype/internal/json.Parse` exposes.
struct JsonParseResult {
    /// Bytes consumed by the top-level `consumeAny`.
    parsed: usize,
    /// Bytes inspected (`parserState.ib`, including partial tokens).
    inspected: usize,
    /// Total input length the parser was run on.
    len: usize,
    /// First token of the document (`JSON_TOK_*`).
    first_token: u16,
    /// Whether every query path was satisfied.
    query_satisfied: bool,
}

/// Ported `parserState` from `mimetype/internal/json`.
struct JsonParser<'q> {
    queries: &'q [JsonQuery],
    inspected: usize,
    max_recursion: usize,
    curr_path: Vec<Vec<u8>>,
    first_token: u16,
    query_satisfied: bool,
}

fn json_parse(kind: JsonQueryKind, raw: &[u8]) -> JsonParseResult {
    let queries = json_queries(kind);
    let mut parser = JsonParser {
        queries,
        inspected: 0,
        max_recursion: 4096,
        curr_path: Vec::new(),
        first_token: 0,
        query_satisfied: false,
    };
    let parsed = parser.consume_any(raw, 0);
    JsonParseResult {
        parsed,
        inspected: parser.inspected,
        first_token: parser.first_token,
        query_satisfied: parser.query_satisfied,
        len: raw.len(),
    }
}

impl JsonParser<'_> {
    fn consume_space(&mut self, bytes: &[u8]) -> usize {
        let mut n = 0;
        while n < bytes.len() && is_json_space(bytes[n]) {
            n += 1;
            self.inspected += 1;
        }
        n
    }

    fn consume_const(&mut self, bytes: &[u8], constant: &[u8]) -> usize {
        let len = bytes.len();
        for (index, expected) in constant.iter().enumerate() {
            if len > index && bytes[index] == *expected {
                self.inspected += 1;
            } else {
                return 0;
            }
        }
        constant.len()
    }

    fn consume_string(&mut self, bytes: &[u8]) -> usize {
        let mut n = 0;
        while n < bytes.len() {
            let byte = bytes[n];
            n += 1;
            self.inspected += 1;
            match byte {
                b'\\' => {
                    if n >= bytes.len() {
                        return 0;
                    }
                    match bytes[n] {
                        b'"' | b'\\' | b'/' | b'b' | b'f' | b'n' | b'r' | b't' => {
                            n += 1;
                            self.inspected += 1;
                        }
                        b'u' => {
                            n += 1;
                            self.inspected += 1;
                            let mut digit = 0;
                            while digit < 4 && n < bytes.len() {
                                if !bytes[n].is_ascii_hexdigit() {
                                    return 0;
                                }
                                n += 1;
                                self.inspected += 1;
                                digit += 1;
                            }
                        }
                        _ => return 0,
                    }
                }
                b'"' => return n,
                _ => {}
            }
        }
        0
    }

    fn consume_number(&mut self, bytes: &[u8]) -> usize {
        let mut got = false;
        let mut index = 0;
        let mut rest = bytes;

        if rest.is_empty() {
            return 0;
        }
        if rest[0] == b'-' {
            rest = &rest[1..];
            index += 1;
            self.inspected += 1;
        }
        while !rest.is_empty() && rest[0].is_ascii_digit() {
            got = true;
            rest = &rest[1..];
            index += 1;
            self.inspected += 1;
        }
        if rest.is_empty() {
            return if got { index } else { 0 };
        }
        if rest[0] == b'.' {
            rest = &rest[1..];
            index += 1;
            self.inspected += 1;
        }
        while !rest.is_empty() && rest[0].is_ascii_digit() {
            got = true;
            rest = &rest[1..];
            index += 1;
            self.inspected += 1;
        }
        if rest.is_empty() {
            return if got { index } else { 0 };
        }
        if got && (rest[0] == b'e' || rest[0] == b'E') {
            rest = &rest[1..];
            index += 1;
            self.inspected += 1;
            got = false;
            if rest.is_empty() {
                return 0;
            }
            if rest[0] == b'+' || rest[0] == b'-' {
                rest = &rest[1..];
                index += 1;
                self.inspected += 1;
            }
            while !rest.is_empty() && rest[0].is_ascii_digit() {
                got = true;
                rest = &rest[1..];
                index += 1;
                self.inspected += 1;
            }
        }
        if got { index } else { 0 }
    }

    fn append_path(&mut self, path: &[u8]) {
        if !self.queries.is_empty() {
            self.curr_path.push(path.to_vec());
        }
    }

    fn pop_last_path(&mut self) {
        if !self.queries.is_empty() {
            self.curr_path.pop();
        }
    }

    fn query_path_match(&self) -> Option<usize> {
        self.queries.iter().position(|query| {
            query.path.len() == self.curr_path.len()
                && query
                    .path
                    .iter()
                    .zip(&self.curr_path)
                    .all(|(expected, actual)| *expected == actual.as_slice())
        })
    }

    fn consume_array(&mut self, bytes: &[u8], level: usize) -> usize {
        self.append_path(b"[");
        if bytes.is_empty() {
            return 0;
        }

        let mut n = 0;
        while n < bytes.len() {
            n += self.consume_space(&bytes[n..]);
            if n >= bytes.len() {
                return 0;
            }
            if bytes[n] == b']' {
                self.inspected += 1;
                self.pop_last_path();
                return n + 1;
            }
            let inner = self.consume_any(&bytes[n..], level);
            if inner == 0 {
                return 0;
            }
            n += inner;
            if n >= bytes.len() {
                return 0;
            }
            match bytes[n] {
                b',' => {
                    n += 1;
                    self.inspected += 1;
                }
                b']' => {
                    self.inspected += 1;
                    return n + 1;
                }
                _ => return 0,
            }
        }
        0
    }

    fn consume_object(&mut self, bytes: &[u8], level: usize) -> usize {
        let mut n = 0;
        while n < bytes.len() {
            n += self.consume_space(&bytes[n..]);
            if n >= bytes.len() {
                return 0;
            }
            if bytes[n] == b'}' {
                self.inspected += 1;
                return n + 1;
            }
            if bytes[n] != b'"' {
                return 0;
            }
            n += 1;
            self.inspected += 1;

            let mut query_matched = None;
            let key_len = self.consume_string(&bytes[n..]);
            if key_len == 0 {
                return 0;
            }
            self.curr_path.push(bytes[n..n + key_len - 1].to_vec());
            if !self.query_satisfied {
                query_matched = self.query_path_match();
            }
            n += key_len;

            n += self.consume_space(&bytes[n..]);
            if n >= bytes.len() {
                return 0;
            }
            if bytes[n] != b':' {
                return 0;
            }
            n += 1;
            self.inspected += 1;
            n += self.consume_space(&bytes[n..]);
            if n >= bytes.len() {
                return 0;
            }

            let value_len = self.consume_any(&bytes[n..], level);
            if value_len == 0 {
                return 0;
            }
            if let Some(matched) = query_matched {
                let query = &self.queries[matched];
                if query.values.is_empty() {
                    self.query_satisfied = true;
                }
                let value = trim_go_space(&bytes[n..n + value_len]);
                if query.values.contains(&value) {
                    self.query_satisfied = true;
                }
            }
            n += value_len;

            if n >= bytes.len() {
                return 0;
            }
            match bytes[n] {
                b',' => {
                    self.pop_last_path();
                    n += 1;
                    self.inspected += 1;
                }
                b'}' => {
                    self.pop_last_path();
                    self.inspected += 1;
                    return n + 1;
                }
                _ => return 0,
            }
        }
        0
    }

    fn consume_any(&mut self, bytes: &[u8], level: usize) -> usize {
        if self.max_recursion != 0 && level > self.max_recursion {
            return 0;
        }
        if self.queries.is_empty() {
            self.query_satisfied = true;
        }
        let mut n = self.consume_space(bytes);
        if n >= bytes.len() {
            return 0;
        }

        let value_len;
        let token;
        match bytes[n] {
            b'"' => {
                n += 1;
                self.inspected += 1;
                value_len = self.consume_string(&bytes[n..]);
                token = JSON_TOK_STRING;
            }
            b'[' => {
                n += 1;
                self.inspected += 1;
                value_len = self.consume_array(&bytes[n..], level + 1);
                token = JSON_TOK_ARRAY;
            }
            b'{' => {
                n += 1;
                self.inspected += 1;
                value_len = self.consume_object(&bytes[n..], level + 1);
                token = JSON_TOK_OBJECT;
            }
            b't' => {
                value_len = self.consume_const(&bytes[n..], b"true");
                token = JSON_TOK_TRUE;
            }
            b'f' => {
                value_len = self.consume_const(&bytes[n..], b"false");
                token = JSON_TOK_FALSE;
            }
            b'n' => {
                value_len = self.consume_const(&bytes[n..], b"null");
                token = JSON_TOK_NULL;
            }
            _ => {
                value_len = self.consume_number(&bytes[n..]);
                token = JSON_TOK_NUMBER;
            }
        }
        if level == 0 {
            self.first_token = token;
        }
        if value_len == 0 {
            return n;
        }
        n += value_len;
        n += self.consume_space(&bytes[n..]);
        n
    }
}

fn is_json_space(byte: u8) -> bool {
    matches!(byte, b' ' | b'\t' | b'\r' | b'\n')
}
/// Ported `magic.NdJSON`: every complete line must be a valid JSON document and
/// only the very last line may be cut by the 4096-byte read limit (for it,
/// inspecting the whole line is enough). At least one line must start with an
/// object or array, and there must be more than one line. The parser is
/// byte-based, like Go's, so invalid UTF-8 inside a string is not a failure.
fn is_ndjson(bytes: &[u8]) -> bool {
    let mut remaining = bytes;
    let mut lines = 0usize;
    let mut objects_or_arrays = 0usize;
    while !remaining.is_empty() {
        let line = take_line(&mut remaining);
        let parsed = json_parse(JsonQueryKind::None, line);
        if remaining.is_empty() {
            if parsed.inspected != line.len() {
                return false;
            }
        } else if parsed.parsed != line.len() {
            return false;
        }
        if parsed.first_token == JSON_TOK_ARRAY || parsed.first_token == JSON_TOK_OBJECT {
            objects_or_arrays += 1;
        }
        lines += 1;
    }
    lines > 1 && objects_or_arrays > 0
}

/// Mirrors `scan.Bytes.Line`: take the bytes before the first `\n` (or the
/// whole input), strip one trailing `\r`, and advance past the newline.
fn take_line<'a>(remaining: &mut &'a [u8]) -> &'a [u8] {
    let (mut line, rest) = match find_subslice(remaining, b"\n") {
        Some(index) => (&remaining[..index], &remaining[index + 1..]),
        None => (*remaining, &[][..]),
    };
    *remaining = rest;
    if line.last() == Some(&b'\r') {
        line = &line[..line.len() - 1];
    }
    line
}

/// Ported `magic.CSV`/`magic.TSV` (`magic.sv`) and `internal/csv.Parser`.
///
/// The parser works on bytes, not `str`: Go never validates UTF-8 here, so a
/// Latin-1/mutated byte inside a field does not stop CSV detection. It also
/// counts quoted fields that span multiple lines, which the previous
/// line-by-line implementation could not do.
fn is_csv(bytes: &[u8], comma: u8) -> bool {
    let mut parser = CsvParser {
        s: bytes,
        comma,
        comment: b'#',
    };

    let (header_fields, has_more) = parser.count_fields();
    if header_fields < 2 || !has_more {
        return false;
    }
    let mut csv_lines = 1;
    loop {
        let (fields, has_more) = parser.count_fields();
        if !has_more && fields == 0 {
            break;
        }
        if fields == header_fields {
            csv_lines += 1;
        } else {
            // `maybeTruncated` signals the input was cut at the read limit, so
            // the last line may be an incomplete CSV record.
            let maybe_truncated = bytes.len() >= DETECTION_SNIFF_LEN;
            if maybe_truncated && fields < header_fields && parser.s.is_empty() {
                break;
            }
            return false;
        }
        if csv_lines >= 10 {
            return true;
        }
    }
    csv_lines >= 2
}

/// Ported `internal/csv.Parser` (count-fields only).
struct CsvParser<'a> {
    s: &'a [u8],
    comma: u8,
    comment: u8,
}

impl<'a> CsvParser<'a> {
    fn read_line(&mut self) -> (&'a [u8], bool) {
        let (line, rest) = match find_subslice(self.s, b"\n") {
            Some(index) => (&self.s[..index + 1], &self.s[index + 1..]),
            None => (self.s, &[][..]),
        };
        self.s = rest;

        let n = line.len();
        if n > 0 && line[n - 1] == b'\r' {
            return (&line[..n - 1], false);
        }
        if n >= 2 && line[n - 2] == b'\r' && line[n - 1] == b'\n' {
            return (&line[..n - 2], true);
        }
        (line, false)
    }

    fn count_fields(&mut self) -> (usize, bool) {
        let mut finished = false;
        let mut line;
        let mut cut_short;
        loop {
            let (next, next_cut_short) = self.read_line();
            if finished {
                return (0, false);
            }
            finished = self.s.is_empty() && next.is_empty();
            if next.len() == length_nl(next) {
                continue; // Skip empty lines.
            }
            if next.first() == Some(&self.comment) {
                continue; // Skip comment lines.
            }
            line = next;
            cut_short = next_cut_short;
            break;
        }

        let mut fields = 0usize;
        'parse_field: loop {
            if line.is_empty() || line[0] != b'"' {
                fields += 1;
                match find_subslice(line, &[self.comma]) {
                    Some(index) => {
                        line = &line[index + 1..];
                        continue 'parse_field;
                    }
                    None => break 'parse_field,
                }
            } else {
                line = &line[1..];
                loop {
                    match find_subslice(line, b"\"") {
                        Some(index) => {
                            line = &line[index + 1..];
                            match line.first().copied() {
                                Some(b'"') => line = &line[1..],
                                Some(byte) if byte == self.comma => {
                                    line = &line[1..];
                                    fields += 1;
                                    continue 'parse_field;
                                }
                                _ if length_nl(line) == line.len() => {
                                    fields += 1;
                                    break 'parse_field;
                                }
                                _ => {}
                            }
                        }
                        None => {
                            if !line.is_empty() || cut_short {
                                let (next, next_cut_short) = self.read_line();
                                line = next;
                                cut_short = next_cut_short;
                            } else {
                                fields += 1;
                                break 'parse_field;
                            }
                        }
                    }
                }
            }
        }
        (fields, fields != 0)
    }
}

fn length_nl(bytes: &[u8]) -> usize {
    if bytes.last() == Some(&b'\n') { 1 } else { 0 }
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
        // `scan.Bytes.Line` strips one trailing `\r` even when the input has
        // no final newline, which matters for a truncated GEDCOM header.
        None => (bytes.strip_suffix(b"\r").unwrap_or(bytes), &[]),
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

/// Ported `magic.Php`: the page form (`<?php` and the short-tag openings) or
/// the PHP shebang. Every `ciPrefix` signature requires at least one byte
/// after it, so a payload that is exactly `<?\n` is not PHP.
fn is_php(bytes: &[u8]) -> bool {
    ci_prefix_with_extra(bytes, b"<?PHP")
        || ci_prefix_with_extra(bytes, b"<?\n")
        || ci_prefix_with_extra(bytes, b"<?\r")
        || ci_prefix_with_extra(bytes, b"<? ")
        || shebang_matches(bytes, PHP_SHEBANGS)
}

/// One `mimetype` shebang signature: the interpreter path, whether
/// `scan.CompactWS` is set and whether `scan.FullWord` is set.
type ShebangSig = (&'static [u8], bool, bool);

const PHP_SHEBANGS: &[ShebangSig] = &[
    (b"/usr/local/bin/php", false, false),
    (b"/usr/bin/php", false, false),
    (b"/usr/bin/env php", true, false),
    (b"/usr/bin/env -S php", true, false),
];

const JS_SHEBANGS: &[ShebangSig] = &[
    (b"/bin/node", false, false),
    (b"/usr/bin/node", false, false),
    (b"/bin/nodejs", false, false),
    (b"/usr/bin/nodejs", false, false),
    (b"/usr/bin/env node", true, false),
    (b"/usr/bin/env -S node", true, false),
    (b"/usr/bin/env nodejs", true, false),
    (b"/usr/bin/env -S nodejs", true, false),
];

const LUA_SHEBANGS: &[ShebangSig] = &[
    (b"/usr/bin/lua", false, true),
    (b"/usr/local/bin/lua", false, true),
    (b"/usr/bin/env lua", true, true),
    (b"/usr/bin/env -S lua", true, true),
];

const PERL_SHEBANGS: &[ShebangSig] = &[
    (b"/usr/bin/perl", false, true),
    (b"/usr/bin/env perl", true, true),
    (b"/usr/bin/env -S perl", true, true),
];

const PYTHON_SHEBANGS: &[ShebangSig] = &[
    (b"/usr/bin/python", false, false),
    (b"/usr/local/bin/python", false, false),
    (b"/usr/bin/env python", true, false),
    (b"/usr/bin/env -S python", true, false),
    (b"/usr/bin/python2", false, false),
    (b"/usr/local/bin/python2", false, false),
    (b"/usr/bin/env python2", true, false),
    (b"/usr/bin/env -S python2", true, false),
    (b"/usr/bin/python3", false, false),
    (b"/usr/local/bin/python3", false, false),
    (b"/usr/bin/env python3", true, false),
    (b"/usr/bin/env -S python3", true, false),
];

const RUBY_SHEBANGS: &[ShebangSig] = &[
    (b"/usr/bin/ruby", false, false),
    (b"/usr/local/bin/ruby", false, false),
    (b"/usr/bin/env ruby", true, false),
    (b"/usr/bin/env -S ruby", true, false),
];

const TCL_SHEBANGS: &[ShebangSig] = &[
    (b"/usr/bin/tcl", false, false),
    (b"/usr/local/bin/tcl", false, false),
    (b"/usr/bin/env tcl", true, false),
    (b"/usr/bin/env -S tcl", true, false),
    (b"/usr/bin/tclsh", false, false),
    (b"/usr/local/bin/tclsh", false, false),
    (b"/usr/bin/env tclsh", true, false),
    (b"/usr/bin/env -S tclsh", true, false),
    (b"/usr/bin/wish", false, false),
    (b"/usr/local/bin/wish", false, false),
    (b"/usr/bin/env wish", true, false),
    (b"/usr/bin/env -S wish", true, false),
];

const SHELL_SHEBANGS: &[ShebangSig] = &[
    (b"/bin/sh", false, true),
    (b"/bin/bash", false, true),
    (b"/usr/local/bin/bash", false, true),
    (b"/usr/bin/env bash", true, true),
    (b"/usr/bin/env -S bash", true, true),
    (b"/bin/csh", false, true),
    (b"/usr/local/bin/csh", false, true),
    (b"/usr/bin/env csh", true, true),
    (b"/usr/bin/env -S csh", true, true),
    (b"/bin/dash", false, true),
    (b"/usr/local/bin/dash", false, true),
    (b"/usr/bin/env dash", true, true),
    (b"/usr/bin/env -S dash", true, true),
    (b"/bin/ksh", false, true),
    (b"/usr/local/bin/ksh", false, true),
    (b"/usr/bin/env ksh", true, true),
    (b"/usr/bin/env -S ksh", true, true),
    (b"/bin/tcsh", false, true),
    (b"/usr/local/bin/tcsh", false, true),
    (b"/usr/bin/env tcsh", true, true),
    (b"/usr/bin/env -S tcsh", true, true),
    (b"/bin/zsh", false, true),
    (b"/usr/local/bin/zsh", false, true),
    (b"/usr/bin/env zsh", true, true),
    (b"/usr/bin/env -S zsh", true, true),
];

/// Ported `magic.shebang` + `scan.Bytes.Match`.
///
/// A valid shebang is `#!`, any leading whitespace, the interpreter path and
/// optional arguments. `CompactWS` lets one space in the signature match a run
/// of input whitespace (`/usr/bin/env  python`); `FullWord` requires the
/// interpreter name to end at a whitespace byte (`#!/bin/sh5` is not a shell
/// script). Note that only Lua/Perl/Shell use `FullWord`; `env python` and
/// `env node` deliberately do not, so `#!/usr/bin/env python\xcc` is Python.
fn shebang_matches(bytes: &[u8], signatures: &[ShebangSig]) -> bool {
    let line = bytes.split(|byte| *byte == b'\n').next().unwrap_or(&[]);
    let line = line.strip_suffix(b"\r").unwrap_or(line);
    if line.len() < 2 || line[0] != b'#' || line[1] != b'!' {
        return false;
    }
    // `line = line[2:]; line.TrimLWS()`.
    let line = trim_start_ws(&line[2..]);
    // Collapsing the input is equivalent to `scan.CompactWS` for the flat
    // signature table above (every signature contains at most one space runs).
    let collapsed = collapse_ascii_ws(line);
    signatures.iter().any(|(signature, compact_ws, full_word)| {
        let haystack: &[u8] = if *compact_ws { &collapsed } else { line };
        if !haystack.starts_with(signature) {
            return false;
        }
        if *full_word && haystack.len() > signature.len() && !is_ascii_ws(haystack[signature.len()])
        {
            return false;
        }
        true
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

/// Ported `charset.fromXML`.
fn xml_declared_charset(window: &[u8]) -> Option<String> {
    let mut cursor = MarkupCursor::new(window);
    loop {
        cursor.trim_lws();
        if cursor.s.len() <= b"<?xml".len() {
            return None;
        }
        let index = find_subslice(cursor.s, b"<?xml")?;
        cursor.advance(index + b"<?xml".len());
        loop {
            let (name, value, has_more) = get_an_attribute(&mut cursor);
            // Go compares the attribute name with `scan.Bytes.Match(name, 0)`,
            // i.e. a prefix match (`encodingfoo` also matches).
            if name.starts_with(b"encoding") && !value.is_empty() {
                return Some(String::from_utf8_lossy(value).into_owned());
            }
            if !has_more {
                break;
            }
        }
    }
}

/// Ported `charset.fromHTML` (the HTML prescan that finds `<meta charset>`).
fn html_meta_charset(window: &[u8]) -> Option<String> {
    const META: &[u8] = b"<META";
    const BODY: &[u8] = b"<BODY";
    let mut cursor = MarkupCursor::new(window);
    loop {
        if cursor.skip_a_comment() {
            continue;
        }
        if cursor.s.len() <= META.len() {
            return None;
        }
        // Abort when <body is reached.
        if cursor.starts_with_ignore_case(BODY) {
            return None;
        }
        if !cursor.starts_with_ignore_case(META) {
            cursor.advance(1);
            continue;
        }
        cursor.advance(META.len());
        let next = cursor.pop();
        if next == 0 || (!is_ascii_ws(next) && next != b'/') {
            return None;
        }

        let mut attr_list: Vec<Vec<u8>> = Vec::new();
        let mut got_pragma = false;
        // 0 = dontKnow, 1 = doNeedPragma, 2 = doNotNeedPragma.
        let mut need_pragma = 0u8;
        let mut charset: Option<String> = None;

        loop {
            let (name, value, has_more) = get_an_attribute(&mut cursor);
            let lowered = name.to_ascii_lowercase();
            if attr_list.contains(&lowered) {
                if !has_more {
                    break;
                }
                continue;
            }
            // Processing step: the pseudo-attribute returned for a malformed
            // tag is only kept when an earlier attribute asked for a pragma.
            if name.is_empty()
                && value.is_empty()
                && (need_pragma == 0 || (need_pragma == 1 && !got_pragma))
            {
                if !has_more {
                    break;
                }
                continue;
            }
            attr_list.push(lowered.clone());
            match lowered.as_slice() {
                b"http-equiv" => {
                    if prefix_ignore_case(value, b"CONTENT-TYPE") {
                        got_pragma = true;
                    }
                }
                b"content" => {
                    if let Some(found) = extract_charset_from_meta(value) {
                        charset = Some(found);
                        need_pragma = 1;
                    }
                }
                b"charset" => {
                    charset = Some(String::from_utf8_lossy(value).into_owned());
                    need_pragma = 2;
                }
                _ => {}
            }
            if !has_more {
                break;
            }
        }

        if need_pragma == 0 || (need_pragma == 1 && !got_pragma) {
            continue;
        }
        return charset.filter(|charset| !charset.is_empty());
    }
}

/// Ported `charset.extractCharsetFromMeta`.
fn extract_charset_from_meta(value: &[u8]) -> Option<String> {
    let mut cursor = MarkupCursor::new(value);
    loop {
        let index = find_subslice(cursor.s, b"charset")?;
        cursor.advance(index + b"charset".len());
        cursor.trim_lws();
        if cursor.pop() != b'=' {
            continue;
        }
        cursor.trim_lws();
        let quote = cursor.peek();
        if quote == 0 {
            return None;
        }
        if quote == b'"' || quote == b'\'' {
            cursor.advance(1);
            let raw = pop_until_byte(&mut cursor, quote);
            return Some(String::from_utf8_lossy(trim_go_space(raw)).into_owned());
        }
        let raw = pop_until_any(&mut cursor, &[b';', b'\t', b'\n', 0x0c, b'\r', b' ']);
        return Some(String::from_utf8_lossy(trim_go_space(raw)).into_owned());
    }
}

/// A cursor over the bytes `mimetype/internal/scan` and `internal/markup` walk.
struct MarkupCursor<'a> {
    s: &'a [u8],
}

impl<'a> MarkupCursor<'a> {
    fn new(bytes: &'a [u8]) -> Self {
        Self { s: bytes }
    }

    fn peek(&self) -> u8 {
        self.s.first().copied().unwrap_or(0)
    }

    fn pop(&mut self) -> u8 {
        match self.s.split_first() {
            Some((&byte, rest)) => {
                self.s = rest;
                byte
            }
            None => 0,
        }
    }

    fn advance(&mut self, n: usize) {
        if n <= self.s.len() {
            self.s = &self.s[n..];
        }
    }

    fn trim_lws(&mut self) {
        while let Some((&first, rest)) = self.s.split_first() {
            if !is_ascii_ws(first) {
                break;
            }
            self.s = rest;
        }
    }

    fn starts_with_ignore_case(&self, prefix: &[u8]) -> bool {
        self.s.len() >= prefix.len() && self.s[..prefix.len()].eq_ignore_ascii_case(prefix)
    }

    /// Ported `markup.SkipAComment`.
    ///
    /// The search starts at `s[2:]` (not after the full `<!--`), so a comment
    /// whose opening and closing `--` overlap is handled the same way as Go.
    fn skip_a_comment(&mut self) -> bool {
        if self.s.starts_with(b"<!--")
            && let Some(index) = find_subslice(&self.s[2..], b"-->")
        {
            self.advance(2 + index + 3);
            return true;
        }
        false
    }
}

/// Ported `markup.GetAnAttribute`.
///
/// One important detail is the unterminated-value case: Go's `getAValue`
/// returns a nil value (and `hasMore = false`) when a quoted value runs past
/// the end of the input. That is why a truncated `<meta content="...charset=`
/// does not declare a charset — and why `<svg xmlns="http://...` is not SVG.
fn get_an_attribute<'a>(cursor: &mut MarkupCursor<'a>) -> (&'a [u8], &'a [u8], bool) {
    while is_ascii_ws(cursor.peek()) || cursor.peek() == b'/' {
        cursor.advance(1);
    }
    if cursor.peek() == b'>' {
        return (&[], &[], false);
    }

    let original = cursor.s;
    let mut end = 0usize;
    loop {
        let byte = cursor.pop();
        if byte == 0 {
            return (&[], &[], false);
        }
        if byte == b'=' && end > 0 {
            let (value, has_more) = get_a_value(cursor);
            return (&original[..end], value, has_more);
        } else if is_ascii_ws(byte) {
            while is_ascii_ws(cursor.peek()) {
                cursor.advance(1);
            }
            if cursor.peek() != b'=' {
                return (&original[..end], &[], true);
            }
            cursor.advance(1);
            while is_ascii_ws(cursor.peek()) {
                cursor.advance(1);
            }
            let (value, has_more) = get_a_value(cursor);
            return (&original[..end], value, has_more);
        } else if byte == b'/' || byte == b'>' {
            return (&original[..end], &[], false);
        }
        end += 1;
    }
}

/// Ported `markup.getAValue`.
fn get_a_value<'a>(cursor: &mut MarkupCursor<'a>) -> (&'a [u8], bool) {
    while is_ascii_ws(cursor.peek()) {
        cursor.advance(1);
    }
    let original = cursor.s;
    let first = cursor.pop();
    if first == 0 {
        return (&[], false);
    }
    let mut end = 1usize;
    match first {
        b'"' | b'\'' => {
            let value = pop_until_byte(cursor, first);
            if cursor.pop() != first {
                return (&[], false);
            }
            (value, cursor.peek() != 0 && cursor.peek() != b'>')
        }
        b'>' => (&[], false),
        _ => loop {
            let byte = cursor.pop();
            if byte == 0 {
                return (&[], false);
            }
            if is_ascii_ws(byte) {
                return (&original[..end], true);
            }
            if byte == b'>' {
                return (&original[..end], false);
            }
            end += 1;
        },
    }
}

/// `scan.Bytes.PopUntil`: consume up to, but not including, `stop`.
fn pop_until_byte<'a>(cursor: &mut MarkupCursor<'a>, stop: u8) -> &'a [u8] {
    match cursor.s.iter().position(|byte| *byte == stop) {
        Some(index) => {
            let prefix = &cursor.s[..index];
            cursor.s = &cursor.s[index..];
            prefix
        }
        None => {
            let prefix = cursor.s;
            cursor.s = &[];
            prefix
        }
    }
}

/// `scan.Bytes.PopUntil` with a set of stop bytes.
fn pop_until_any<'a>(cursor: &mut MarkupCursor<'a>, stop: &[u8]) -> &'a [u8] {
    match cursor.s.iter().position(|byte| stop.contains(byte)) {
        Some(index) => {
            let prefix = &cursor.s[..index];
            cursor.s = &cursor.s[index..];
            prefix
        }
        None => {
            let prefix = cursor.s;
            cursor.s = &[];
            prefix
        }
    }
}

fn prefix_ignore_case(bytes: &[u8], prefix: &[u8]) -> bool {
    bytes.len() >= prefix.len() && bytes[..prefix.len()].eq_ignore_ascii_case(prefix)
}

/// Ported `bytes.TrimSpace`: trims the whitespace runes at both ends, leaving
/// invalid UTF-8 bytes untouched (Go decodes them as `RuneError`).
fn trim_go_space(bytes: &[u8]) -> &[u8] {
    let mut start = None;
    let mut end = 0usize;
    let mut index = 0usize;
    while index < bytes.len() {
        let (is_space, width) = match decode_utf8_char(&bytes[index..]) {
            Some((character, width)) => (character.is_whitespace(), width),
            None => (false, 1),
        };
        if !is_space {
            if start.is_none() {
                start = Some(index);
            }
            end = index + width;
        }
        index += width;
    }
    match start {
        Some(start) => &bytes[start..end],
        None => &[],
    }
}

fn decode_utf8_char(bytes: &[u8]) -> Option<(char, usize)> {
    let width = match bytes.first()? {
        0x00..=0x7f => 1,
        0xc2..=0xdf => 2,
        0xe0..=0xef => 3,
        0xf0..=0xf4 => 4,
        _ => return None,
    };
    if bytes.len() < width {
        return None;
    }
    let text = std::str::from_utf8(&bytes[..width]).ok()?;
    Some((text.chars().next()?, width))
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

    /// Edge cases from the W20 text-subtree differential run (labels captured
    /// from the Go oracle). These pin the byte-level JSON/NDJSON/CSV parsers,
    /// the Go attribute parser (unterminated values), the shebang `FullWord`
    /// flags and the `text` child order.
    #[test]
    fn detects_go_mimetype_text_edges() {
        let cases: &[(&[u8], &str)] = &[
            // A lone `{` is JSON in Go: `consumeAny` consumes the brace and
            // the parser reports it parsed the whole input.
            (b"{", "application/json"),
            (b"{\"a\":1}", "application/json"),
            // Go's JSON parser is byte-based: invalid UTF-8 in strings is fine.
            (b"{\"a\":\"\x9c\"}", "application/json"),
            (
                b"{\"bomFormat\": \"CycloneDX\", \"\x8cpecVersion\": \"1.2\"}",
                "application/vnd.cyclonedx+json",
            ),
            // Only the last NDJSON line may be cut by the read limit.
            (
                b"{\"key\":\"val\"}\n{\"key\":\"val\"",
                "application/x-ndjson",
            ),
            // CSV works on bytes, not `str`.
            (b"1,2\n\xddabc\",\"def\"\na,\"b", "text/csv"),
            // A shell shebang line is a CSV comment, and CSV is checked before
            // the shell child in `tree.go`.
            (b"#!/bin/sh\na,b\n1,2\n", "text/csv"),
            // An unterminated SVG attribute value is not an attribute.
            (
                b"<svg xmlns=\"http://www.w3.org/2000/svg",
                "text/plain; charset=utf-8",
            ),
            // Truncated XML/HTML charset declarations fall back to plain text.
            (
                b"<?xml version=\"1.0\" encoding=\"U",
                "text/xml; charset=utf-8",
            ),
            (
                b"<Html><Head><metA Http-EquiV=\"Content-Type\" Content=\"text/html; charset=iso-8859",
                "text/html; charset=utf-8",
            ),
            // `env python` is not a FullWord signature: a mutated suffix is
            // still Python. Lua's direct path is FullWord.
            (b"#!/usr/bin/env python\xcc", "text/x-python"),
            (b"#!/usr/bin/lua5.4\n", "text/plain; charset=utf-8"),
            // A PHP short tag needs one byte after it.
            (b"<?\n", "text/plain; charset=utf-8"),
            // GEDCOM's `Line()` strips a trailing `\r` even without `\n`.
            (b"0 HEAD\r\n1 GEDC\r", "text/vnd.familysearch.gedcom"),
        ];
        for (input, expected) in cases {
            assert_eq!(
                detect_content_type(input),
                *expected,
                "input {:?}",
                String::from_utf8_lossy(&input[..input.len().min(48)])
            );
        }
    }

    fn padded(prefix: &[u8], length: usize) -> Vec<u8> {
        let mut bytes = prefix.to_vec();
        bytes.resize(length, 0);
        bytes
    }

    /// Fixture matrix captured from the Go oracle (`mimetype` v1.4.16, the
    /// library PocketBase v0.42.3 stores `Content-Type` from) for the formats
    /// the ticket calls out plus the aliases where `mimetype` needs a
    /// dedicated signature.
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
    /// format differently, plus additional signature checks ported from Go.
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
            (
                "bmp",
                {
                    // `BM` plus a Windows 3.x DIB header size at offset 14.
                    let mut bytes = b"BM".to_vec();
                    bytes.resize(14, 0);
                    bytes.extend_from_slice(&40u32.to_le_bytes());
                    bytes.resize(64, 0);
                    bytes
                },
                "image/bmp",
            ),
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

    /// Go's `readLong` requires `int(sid) < c.satLen()` before reading a
    /// sector. An empty or truncated SAT therefore yields no chain bytes, even
    /// when the sector itself is inside the file. Without this guard a mutated
    /// header could expose a fake root directory entry (e.g. the MSI CLSID)
    /// that Go never sees.
    #[test]
    fn ole_chain_requires_a_sat_entry() {
        let bytes = vec![0u8; 1024];
        assert!(read_ole_chain(&bytes, 512, &[], 0).is_empty());
        assert!(read_ole_chain(&bytes, 512, &[-1], 1).is_empty());
        assert_eq!(read_ole_chain(&bytes, 512, &[-1], 0).len(), 512);
    }

    /// Go's `magic.Ppt` searches for a malformed byte literal: after
    /// `t\x00` it continues with ` \x00D` (space, NUL, `D`), so a well-formed
    /// UTF-16LE `PowerPoint Document` stream is *not* matched. A CDF whose
    /// directory parsing degrades to generic but that contains a proper wide
    /// PowerPoint marker therefore stays `application/x-ole-storage` in Go.
    /// The byte sequence spelled exactly like the Go literal still matches.
    #[test]
    fn ole_ppt_wide_marker_matches_go_literal_not_utf16() {
        fn generic_cdf_with_marker(marker: &[u8]) -> Vec<u8> {
            let mut bytes = vec![0u8; 1200];
            bytes[..8].copy_from_slice(&OLE_MAGIC);
            // A sector shift above 20 makes the CDF parser report "generic",
            // leaving the PPT fallback heuristics as the only detector.
            bytes[30..32].copy_from_slice(&21u16.to_le_bytes());
            bytes[48..52].copy_from_slice(&0xffff_ffffu32.to_le_bytes());
            bytes[1156..1156 + marker.len()].copy_from_slice(marker);
            bytes
        }

        let utf16 = b"P\x00o\x00w\x00e\x00r\x00P\x00o\x00i\x00n\x00t\x00 \x00D\x00o\x00c\x00u\x00m\x00e\x00n\x00t";
        assert_eq!(
            detect_content_type(&generic_cdf_with_marker(utf16)),
            "application/x-ole-storage"
        );
        // Byte-for-byte the Go literal (the missing NUL after the space).
        assert_eq!(
            detect_content_type(&generic_cdf_with_marker(PPT_WIDE_MARKER)),
            "application/vnd.ms-powerpoint"
        );
        assert_ne!(PPT_WIDE_MARKER, utf16);
    }

    #[test]
    fn ole_printable_low_bytes_stops_at_nul_and_keeps_printables() {
        assert_eq!(ole_printable_low_bytes(b"A\x01B\0C", 1), b"AB");
        assert_eq!(ole_printable_low_bytes(&[b'W', 0, b'o', 0, 0, 0], 2), b"Wo");
        assert!(ole_printable_low_bytes(&[0, 0], 2).is_empty());
    }
}
