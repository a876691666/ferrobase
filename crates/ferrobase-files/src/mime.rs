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
const DETECTION_SNIFF_LEN: usize = 3072;

/// Detects the content type of `bytes` from magic bytes and a text heuristic.
///
/// Magic bytes win; when they are unknown but the prefix is valid UTF-8 text
/// the type is one of `text/html`, `application/json`, `application/xml` or
/// `text/plain`, otherwise `application/octet-stream`.
pub fn detect_content_type(bytes: &[u8]) -> String {
    if let Some(kind) = infer::get(sniff(bytes)) {
        return kind.mime_type().to_ascii_lowercase();
    }
    if looks_like_text(bytes) {
        return sniff_text_type(bytes).to_string();
    }
    OCTET_STREAM.to_string()
}

/// Detects the content type of an upload, using the filename extension to
/// recover types that pure magic-byte detection cannot represent.
///
/// The extension is only preferred when magic bytes report a generic
/// container (`application/zip`), or when magic bytes are absent but the data
/// looks like text and the extension describes a textual type
/// (`text/*`, `application/json`, `image/svg+xml`, ...). A `.png` file that
/// actually contains HTML is therefore still detected as `text/html` and can
/// be rejected by the configured mime allow-list.
pub fn detect_content_type_with_name(bytes: &[u8], filename: &str) -> String {
    let magic = infer::get(sniff(bytes)).map(|kind| kind.mime_type().to_ascii_lowercase());
    let by_extension = mime_guess::from_path(filename)
        .first_raw()
        .map(normalize_mime);

    match magic {
        Some(magic) if !is_container_mime(&magic) => magic,
        Some(magic) => match by_extension {
            Some(extension) if extension != magic => extension,
            _ => magic,
        },
        None => {
            if looks_like_text(bytes) {
                match by_extension {
                    Some(extension) if is_textual_mime(&extension) => extension,
                    _ => sniff_text_type(bytes).to_string(),
                }
            } else {
                // Go's `mimetype` falls back to the `application/octet-stream`
                // root type here; it never trusts a binary extension alone, so
                // neither do we (a higher-level caller may still declare one).
                OCTET_STREAM.to_string()
            }
        }
    }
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
    if looks_like_text(bytes) {
        return Some(".txt".to_string());
    }
    None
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

fn is_container_mime(mime: &str) -> bool {
    matches!(
        mime,
        "application/zip" | "application/x-zip-compressed" | "application/octet-stream"
    )
}

fn is_textual_mime(mime: &str) -> bool {
    mime.starts_with("text/")
        || matches!(
            mime,
            "application/json"
                | "application/xml"
                | "application/xhtml+xml"
                | "application/javascript"
                | "application/x-javascript"
                | "application/yaml"
                | "application/x-yaml"
                | "application/x-sh"
                | "image/svg+xml"
        )
}

/// Best-effort classification of textual payloads that have no magic bytes.
fn sniff_text_type(bytes: &[u8]) -> &'static str {
    let prefix = sniff(bytes);
    let text = match std::str::from_utf8(prefix) {
        Ok(text) => text,
        Err(err) if err.error_len().is_none() => {
            std::str::from_utf8(&prefix[..err.valid_up_to()]).unwrap_or_default()
        }
        Err(_) => return OCTET_STREAM,
    };
    let trimmed = text.trim_start_matches('\u{feff}').trim_start();
    let lower = trimmed
        .chars()
        .take(64)
        .collect::<String>()
        .to_ascii_lowercase();

    if lower.starts_with("<!doctype html") || lower.starts_with("<html") {
        return "text/html";
    }
    if lower.starts_with("<?xml") {
        return "application/xml";
    }
    if (lower.starts_with('{') || lower.starts_with('['))
        && serde_json::from_str::<serde_json::Value>(trimmed).is_ok()
    {
        return "application/json";
    }
    TEXT_PLAIN
}

/// Heuristic used to classify UTF-8 text the way Go's `mimetype` does.
fn looks_like_text(bytes: &[u8]) -> bool {
    let prefix = sniff(bytes);
    if prefix.is_empty() || prefix.contains(&0) {
        return false;
    }
    let valid = match std::str::from_utf8(prefix) {
        Ok(text) => text,
        Err(err) if err.error_len().is_none() => {
            // Only an incomplete code point at the sniff boundary is tolerated.
            std::str::from_utf8(&prefix[..err.valid_up_to()]).unwrap_or_default()
        }
        Err(_) => return false,
    };
    !valid
        .chars()
        .any(|c| c.is_control() && !matches!(c, '\t' | '\n' | '\r' | '\u{0c}'))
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

    #[test]
    fn detects_common_types_from_magic_bytes() {
        assert_eq!(detect_content_type(PNG_1X1), "image/png");
        assert_eq!(detect_content_type(b"%PDF-1.7\n..."), "application/pdf");
        assert_eq!(detect_content_type(b"hello world"), "text/plain");
        assert_eq!(
            detect_content_type(&[0x00, 0x01, 0x02, 0xff]),
            "application/octet-stream"
        );
        assert_eq!(detect_content_type(b"<!DOCTYPE html><p>x</p>"), "text/html");
        assert_eq!(detect_content_type(br#"{"a":1}"#), "application/json");
    }

    #[test]
    fn prefers_extension_for_office_documents() {
        // A zip container with a docx extension must not be labelled "zip".
        let mut zip = vec![0x50, 0x4b, 0x03, 0x04];
        zip.extend_from_slice(&[0u8; 64]);
        let detected = detect_content_type_with_name(&zip, "report_ab12cd34ef.docx");
        assert_eq!(
            detected,
            "application/vnd.openxmlformats-officedocument.wordprocessingml.document"
        );

        // ... but a mislabeled HTML upload is still detected as text.
        assert_eq!(
            detect_content_type_with_name(b"<html>hi</html>", "fake_ab12cd34ef.png"),
            "text/html"
        );

        // ... and a textual extension is honored when no magic bytes exist.
        assert_eq!(
            detect_content_type_with_name(b"body { color: red }", "app_ab12cd34ef.css"),
            "text/css"
        );
        assert_eq!(
            detect_content_type_with_name(PNG_1X1, "logo_ab12cd34ef.png"),
            "image/png"
        );

        // Binary data with no known magic signature is never trusted just
        // because of its extension (Go's mimetype behaves the same way).
        assert_eq!(
            detect_content_type_with_name(&[0x00, 0xff, 0x01, 0x02], "fake_ab12cd34ef.png"),
            "application/octet-stream"
        );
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
