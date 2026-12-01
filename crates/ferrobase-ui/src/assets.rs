//! Compile-time embedding of the PocketBase admin UI build.
//!
//! The files under `assets/ui/` are a verbatim copy of PocketBase v0.42.3
//! `ui/dist`; see `NOTICE.md` in the crate root for provenance and licenses.

use std::borrow::Cow;
use std::collections::HashSet;
use std::sync::LazyLock;
use std::time::{Duration, SystemTime};

use rust_embed::RustEmbed;

/// The embedded asset tree (`crates/ferrobase-ui/assets/ui`).
#[derive(RustEmbed)]
#[folder = "assets/ui"]
struct Embedded;

/// A single admin UI file.
///
/// The bytes are exactly the ones shipped in PocketBase's `ui/dist`: the
/// server never rewrites, minifies or injects anything into the dashboard
/// assets.
///
/// Every asset also carries the build metadata `rust-embed` emits for it
/// ([`Asset::etag`], [`Asset::last_modified`]). Both values are baked into the
/// binary at compile time or computed from the file contents; neither depends
/// on the process start time, so they stay stable across restarts and are
/// identical in every request.
#[derive(Debug, Clone)]
pub struct Asset {
    /// Path relative to the UI root, with `/` separators
    /// (e.g. `assets/index-C2y6DcSI.js`). It is normalized: no leading or
    /// trailing slash, no `.` or `..` segments.
    pub path: String,
    /// Raw file contents.
    pub bytes: Cow<'static, [u8]>,
    /// Complete `Content-Type` header value, including `charset=utf-8` for
    /// textual types (matching Go's `mime` package, which PocketBase uses).
    pub content_type: String,
    /// SHA-256 of `bytes`, captured from the build metadata.
    sha256: [u8; 32],
    /// Last modification time in seconds since the Unix epoch, from the build
    /// metadata. `SOURCE_DATE_EPOCH` is honored by `rust-embed`, so reproducible
    /// builds keep a reproducible timestamp.
    last_modified_secs: Option<u64>,
}

impl Asset {
    /// Length of the file in bytes.
    #[must_use]
    pub fn len(&self) -> usize {
        self.bytes.len()
    }

    /// Whether the file is empty.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.bytes.is_empty()
    }

    /// SHA-256 of the file contents.
    #[must_use]
    pub fn sha256(&self) -> [u8; 32] {
        self.sha256
    }

    /// Lowercase hex SHA-256 of the file contents.
    #[must_use]
    pub fn sha256_hex(&self) -> String {
        hex_lower(&self.sha256)
    }

    /// Strong HTTP entity tag for the file, e.g. `"9f86d081..."`.
    ///
    /// A strong tag is correct here: the bytes are immutable for a given
    /// binary and are served byte-for-byte, so identical tags really do mean
    /// byte-identical representations.
    #[must_use]
    pub fn etag(&self) -> String {
        format!("\"{}\"", self.sha256_hex())
    }

    /// The file's build-time last modification time.
    ///
    /// Returns `None` when the platform/filesystem did not expose a timestamp
    /// at build time (the HTTP response then omits `Last-Modified` but still
    /// carries the content-hash `ETag`).
    #[must_use]
    pub fn last_modified(&self) -> Option<SystemTime> {
        self.last_modified_secs
            .and_then(|secs| SystemTime::UNIX_EPOCH.checked_add(Duration::from_secs(secs)))
    }
}

/// Lowercase hexadecimal encoding (no external dependency needed).
fn hex_lower(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push(char::from(HEX[usize::from(byte >> 4)]));
        out.push(char::from(HEX[usize::from(byte & 0x0f)]));
    }
    out
}

/// Read-only, zero-copy view over the embedded dashboard files.
///
/// The type is a namespace only: it cannot be instantiated and every lookup is
/// served straight from the binary (release builds) or from the embedded
/// snapshot (debug builds, via `rust-embed`'s `debug-embed` feature).
pub struct Assets(());

/// All embedded paths, sorted. Built once on first use.
static PATHS: LazyLock<Vec<String>> = LazyLock::new(|| {
    let mut paths: Vec<String> = Embedded::iter().map(Cow::into_owned).collect();
    paths.sort();
    paths
});

/// Every directory that contains at least one embedded file, built once.
static DIRS: LazyLock<HashSet<String>> = LazyLock::new(|| {
    let mut dirs = HashSet::new();
    for path in PATHS.iter() {
        let mut idx = 0;
        while let Some(pos) = path[idx..].find('/') {
            let end = idx + pos;
            dirs.insert(path[..end].to_owned());
            idx = end + 1;
        }
    }
    dirs
});

/// Total size of all embedded files, computed once.
static TOTAL_BYTES: LazyLock<usize> = LazyLock::new(|| {
    PATHS
        .iter()
        .filter_map(|path| Embedded::get(path))
        .map(|file| file.data.len())
        .sum()
});

impl Assets {
    /// Number of embedded files (97 for PocketBase v0.42.3).
    #[must_use]
    pub fn count() -> usize {
        PATHS.len()
    }

    /// Sum of the sizes of all embedded files in bytes.
    #[must_use]
    pub fn total_bytes() -> usize {
        *TOTAL_BYTES
    }

    /// All embedded file paths, sorted, relative to the UI root.
    pub fn paths() -> impl Iterator<Item = &'static str> {
        PATHS.iter().map(String::as_str)
    }

    /// Look up a file by its path relative to the UI root.
    ///
    /// Returns `None` for missing files, for anything that escapes the asset
    /// root (`..`, backslashes, NUL bytes) and for directory paths.
    #[must_use]
    pub fn get(path: &str) -> Option<Asset> {
        let normalized = normalize(path)?;
        if normalized.is_empty() {
            return None;
        }
        let file = Embedded::get(&normalized)?;
        let content_type = content_type_for(&normalized);
        Some(Asset {
            path: normalized,
            bytes: file.data,
            content_type,
            sha256: file.metadata.sha256_hash(),
            last_modified_secs: file.metadata.last_modified(),
        })
    }

    /// Whether `path` names a directory that contains at least one asset.
    ///
    /// The UI root itself (`""` or `"/"`) is not reported as a directory; the
    /// router treats it as the index page.
    #[must_use]
    pub fn is_dir(path: &str) -> bool {
        normalize(path).is_some_and(|normalized| DIRS.contains(&normalized))
    }

    /// Whether `path` exists either as a file or as a directory.
    #[must_use]
    pub fn contains(path: &str) -> bool {
        Assets::get(path).is_some() || Assets::is_dir(path)
    }
}

/// Normalize a UI-relative path:
///
/// * strips any number of leading slashes,
/// * collapses repeated slashes and `.` segments,
/// * rejects `..` segments, backslashes and NUL bytes (path traversal),
/// * strips trailing slashes.
///
/// Returns `None` for paths that escape the asset root.
fn normalize(path: &str) -> Option<String> {
    if path.contains('\0') || path.contains('\\') {
        return None;
    }
    let mut segments: Vec<&str> = Vec::new();
    for segment in path.trim_start_matches('/').split('/') {
        match segment {
            "" | "." => {}
            ".." => return None,
            other => segments.push(other),
        }
    }
    Some(segments.join("/"))
}

/// Deterministic `Content-Type` for the extensions present in the dashboard.
///
/// The explicit table pins the values to what Go's `mime` package (and hence
/// PocketBase) returns, so the served headers do not drift with
/// `mime_guess`'s database updates. Unknown extensions fall back to
/// `mime_guess`, then to `application/octet-stream`.
fn content_type_for(path: &str) -> String {
    let base: Cow<'static, str> = match extension(path).as_deref() {
        Some("js" | "mjs") => Cow::Borrowed("text/javascript"),
        Some("css") => Cow::Borrowed("text/css"),
        Some("html" | "htm") => Cow::Borrowed("text/html"),
        Some("svg") => Cow::Borrowed("image/svg+xml"),
        Some("png") => Cow::Borrowed("image/png"),
        Some("jpg" | "jpeg") => Cow::Borrowed("image/jpeg"),
        Some("gif") => Cow::Borrowed("image/gif"),
        Some("webp") => Cow::Borrowed("image/webp"),
        Some("ico") => Cow::Borrowed("image/vnd.microsoft.icon"),
        Some("woff2") => Cow::Borrowed("font/woff2"),
        Some("woff") => Cow::Borrowed("font/woff"),
        Some("ttf") => Cow::Borrowed("font/ttf"),
        Some("json") => Cow::Borrowed("application/json"),
        Some("map") => Cow::Borrowed("application/json"),
        Some("md") => Cow::Borrowed("text/markdown"),
        Some("txt") => Cow::Borrowed("text/plain"),
        Some("wasm") => Cow::Borrowed("application/wasm"),
        Some("pdf") => Cow::Borrowed("application/pdf"),
        Some(_) | None => Cow::Owned(
            mime_guess::from_path(path)
                .first_or_octet_stream()
                .to_string(),
        ),
    };

    if base.starts_with("text/") && !base.contains("charset=") {
        format!("{base}; charset=utf-8")
    } else {
        base.into_owned()
    }
}

/// Lowercased extension of the last path segment, if any.
fn extension(path: &str) -> Option<String> {
    let last_segment = path.rsplit('/').next().unwrap_or(path);
    last_segment
        .rsplit_once('.')
        .map(|(_, ext)| ext.to_ascii_lowercase())
        .filter(|ext| !ext.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn index_is_embedded() {
        let index = Assets::get("index.html").expect("index.html must be embedded");
        assert_eq!(index.path, "index.html");
        assert_eq!(index.content_type, "text/html; charset=utf-8");
        assert!(!index.is_empty());
    }

    #[test]
    fn leading_slash_is_accepted() {
        assert!(Assets::get("/index.html").is_some());
        assert!(Assets::get("//index.html").is_some());
    }

    #[test]
    fn traversal_is_rejected() {
        assert!(Assets::get("../Cargo.toml").is_none());
        assert!(Assets::get("assets/../../Cargo.toml").is_none());
        assert!(Assets::get("..\\Cargo.toml").is_none());
        assert!(Assets::get("index.html\0").is_none());
        assert!(!Assets::is_dir(".."));
    }

    #[test]
    fn directories_are_detected() {
        assert!(Assets::is_dir("assets"));
        assert!(Assets::is_dir("fonts/ibm-plex-sans"));
        assert!(!Assets::is_dir("assets/index-C2y6DcSI.js"));
        assert!(!Assets::is_dir(""));
    }

    #[test]
    fn content_types_match_pocketbase() {
        assert_eq!(
            content_type_for("assets/index-C2y6DcSI.js"),
            "text/javascript; charset=utf-8"
        );
        assert_eq!(
            content_type_for("assets/index-Cx1HYrDT.css"),
            "text/css; charset=utf-8"
        );
        assert_eq!(content_type_for("images/logo.svg"), "image/svg+xml");
        assert_eq!(
            content_type_for("fonts/remixicon/remixicon.woff2"),
            "font/woff2"
        );
        assert_eq!(content_type_for("images/favicon.png"), "image/png");
        assert_eq!(
            content_type_for("fonts/ibm-plex-sans/README.md"),
            "text/markdown; charset=utf-8"
        );
    }

    #[test]
    fn asset_inventory_is_complete() {
        // Guard against a partial copy of `ui/dist`.
        assert_eq!(Assets::count(), 97);
        assert_eq!(Assets::total_bytes(), 3_041_528);
    }

    #[test]
    fn assets_expose_stable_content_validators() {
        let index = Assets::get("index.html").expect("index.html embedded");
        assert_eq!(index.etag(), format!("\"{}\"", index.sha256_hex()));
        assert_eq!(index.sha256_hex().len(), 64);
        assert!(
            index
                .sha256_hex()
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
        );

        // Re-reading the asset (a new process, in production) yields the same
        // metadata: it is baked into the binary, not sampled at runtime.
        let again = Assets::get("index.html").expect("index.html embedded");
        assert_eq!(index.sha256(), again.sha256());
        assert_eq!(index.last_modified(), again.last_modified());
        assert_eq!(index.etag(), again.etag());

        // Content-derived tags differ between files and ignore the path.
        let css = Assets::get("assets/index-Cx1HYrDT.css").expect("css embedded");
        assert_ne!(index.sha256(), css.sha256());
        assert_ne!(index.etag(), css.etag());

        // Embedded files carry a build timestamp on every supported platform.
        // (`SOURCE_DATE_EPOCH=0` is legitimate for reproducible builds, so only
        // the presence of a timestamp is asserted.)
        assert!(index.last_modified().is_some());
    }
}
