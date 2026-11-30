//! Compile-time embedding of the PocketBase admin UI build.
//!
//! The files under `assets/ui/` are a verbatim copy of PocketBase v0.42.3
//! `ui/dist`; see `NOTICE.md` in the crate root for provenance and licenses.

use std::borrow::Cow;
use std::collections::HashSet;
use std::sync::LazyLock;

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
        assert_eq!(Assets::total_bytes(), 3_038_676);
    }
}
