//! PocketBase-compatible filename normalization and storage-key validation.
//!
//! The normalization algorithm is a faithful port of
//! `tools/filesystem/file.go:normalizeName` from PocketBase v0.42.3:
//!
//! 0. Reduce the name to its final path component (`filepath.Base`, mirroring
//!    Go's `mime/multipart.Part.FileName()`), so `../../evil.png` becomes
//!    `evil.png` and can never introduce a path separator.
//! 1. Keep at most the last 300 bytes of the original name.
//! 2. Extract the extension (double extensions such as `.tar.gz` are kept).
//! 3. Strip every character outside `[\w.*\-+=#]` from the extension, trim
//!    dots, and fall back to content detection when the extension is empty.
//! 4. Limit the extension to the last 20 characters.
//! 5. `snake_case` the remaining name, trim leading dots, append a random
//!    suffix when the name would be shorter than 3 characters and cut it at
//!    100 characters.
//! 6. Always append `_<10 random [a-z0-9]>` before the extension.
//!
//! A generated name therefore always looks like `my_file_ab12cd34ef.tar.gz`.

use crate::error::{Result, StorageError};
use crate::mime;

/// Maximum number of bytes kept from the *end* of the original filename.
pub const MAX_ORIGINAL_NAME_BYTES: usize = 300;

/// Maximum length in bytes of the snake-cased name part (before the random
/// suffix).
pub const MAX_CLEAN_NAME_BYTES: usize = 100;

/// Length of the random suffix appended to every stored filename.
pub const RANDOM_SUFFIX_LEN: usize = 10;

/// Maximum length in bytes of the sanitized extension, including the leading
/// dot.
pub const MAX_EXTENSION_BYTES: usize = 20;

/// Maximum length in bytes of a single storage path component (collection id,
/// record id or filename).
pub const MAX_COMPONENT_BYTES: usize = 255;

/// Maximum length in bytes of a full storage key.
pub const MAX_KEY_BYTES: usize = 4096;

/// Alphabet used by PocketBase for the random filename suffix.
pub const RANDOM_ALPHABET: &[u8; 36] = b"abcdefghijklmnopqrstuvwxyz0123456789";

/// Generates a random string of `len` characters from
/// [`RANDOM_ALPHABET`] (`a-z0-9`), matching Go's
/// `security.RandomStringWithAlphabet`.
///
/// The operating system CSPRNG is used; if it is unavailable the function
/// falls back to a process-unique hashed seed instead of panicking.
pub fn random_string(len: usize) -> String {
    let mut out = String::with_capacity(len);
    let mut buf = [0u8; 64];
    // 252 == 36 * 7; rejecting bytes >= 252 keeps the distribution uniform.
    const LIMIT: u8 = 252;

    while out.len() < len {
        fill_random(&mut buf);
        for &byte in &buf {
            if byte < LIMIT {
                out.push(RANDOM_ALPHABET[(byte % 36) as usize] as char);
                if out.len() == len {
                    break;
                }
            }
        }
    }

    out
}

/// Fills `dest` with random bytes, falling back to a hashed time/counter seed
/// when the OS RNG is unavailable.
fn fill_random(dest: &mut [u8]) {
    if getrandom::fill(dest).is_ok() {
        return;
    }

    use std::collections::hash_map::RandomState;
    use std::hash::{BuildHasher, Hasher};
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};

    static COUNTER: AtomicU64 = AtomicU64::new(0);

    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    let tick = COUNTER.fetch_add(1, Ordering::Relaxed);
    let mut seed = Vec::with_capacity(32);
    for chunk in dest.chunks_mut(8) {
        let mut hasher = RandomState::new().build_hasher();
        hasher.write_u64(nanos);
        hasher.write_u64(tick);
        hasher.write_usize(seed.len());
        let value = hasher.finish().to_le_bytes();
        chunk.copy_from_slice(&value[..chunk.len()]);
        seed.extend_from_slice(&value);
    }
}

/// Returns the last element of `name`, like Go's `filepath.Base`.
///
/// PocketBase receives upload filenames through Go's
/// `mime/multipart.Part.FileName()`, which applies `filepath.Base` before the
/// name ever reaches `normalizeName`. That is why a multipart upload named
/// `../../evil.png` is stored as `evil_<rand>.png` (and its
/// `original-filename` metadata is `evil.png`) instead of keeping any path
/// component.
///
/// This is a byte-for-byte port of `filepath.Base` on Unix: only `/` is a
/// separator (`\` is an ordinary character, exactly like the Go oracle on
/// macOS/Linux), trailing slashes are dropped, an all-slashes input yields
/// `/`, and an empty input yields `.`.
pub fn filepath_base(name: &str) -> &str {
    if name.is_empty() {
        return ".";
    }

    let mut end = name.len();
    while end > 0 && name.as_bytes()[end - 1] == b'/' {
        end -= 1;
    }
    if end == 0 {
        return "/";
    }

    match name[..end].rfind('/') {
        Some(index) => &name[index + 1..end],
        None => &name[..end],
    }
}

/// Extracts the extension (with leading dot) from `name`, supporting double
/// extensions (`test.tar.gz` → `.tar.gz`).
///
/// This differs from [`std::path::Path::extension`], which would return only
/// `.gz`. Returns `""` when no dot is present.
pub fn extract_extension(name: &str) -> &str {
    let Some(primary_dot) = name.rfind('.') else {
        return "";
    };

    match name[..primary_dot].rfind('.') {
        Some(secondary_dot) => &name[secondary_dot..],
        None => &name[primary_dot..],
    }
}

/// Converts `input` to PocketBase's snake_case form.
///
/// Words are split on every character that is not an ASCII letter or digit
/// (this includes `_`, matching Go's `[\W_]+` split). Uppercase runs are
/// preserved (`myTestDB` → `my_test_db`) and the result is lowercased.
pub fn snakecase(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for word in input.split(|c: char| !c.is_ascii_alphanumeric()) {
        if word.is_empty() {
            continue;
        }
        if !out.is_empty() {
            out.push('_');
        }
        let chars: Vec<char> = word.chars().collect();
        for (index, &c) in chars.iter().enumerate() {
            if c.is_ascii_uppercase() && index > 0 && !chars[index - 1].is_ascii_uppercase() {
                out.push('_');
            }
            out.push(c);
        }
    }
    out.make_ascii_lowercase();
    out
}

/// Normalizes an original upload filename exactly like PocketBase does, but
/// without a content sample (so an extension-less filename keeps no
/// extension).
///
/// Every call returns a fresh random suffix; callers that need to keep the
/// same name should reuse the returned value.
pub fn normalize_filename(original_name: &str) -> String {
    normalize_inner(original_name, None)
}

/// Normalizes an original upload filename, detecting the extension from the
/// file content when the original name has none (mirrors
/// `normalizeName` + `detectExtension`).
pub fn normalize_filename_with_content(original_name: &str, content: &[u8]) -> String {
    normalize_inner(original_name, Some(content))
}

fn normalize_inner(original_name: &str, content: Option<&[u8]>) -> String {
    // Go applies `filepath.Base` while parsing the multipart form, before
    // `normalizeName` runs. Applying it here as well keeps every entry point
    // (including `Upload::new` with a trusted caller-supplied name) free of
    // path components and makes the stem/extension rules identical.
    let name = cut_tail(filepath_base(original_name), MAX_ORIGINAL_NAME_BYTES);
    let original_ext = extract_extension(name);

    let mut clean_ext = format!(".{}", sanitize_extension(original_ext).trim_matches('.'));
    if clean_ext == "." {
        clean_ext = content.and_then(mime::detect_extension).unwrap_or_default();
    }
    if clean_ext.len() > MAX_EXTENSION_BYTES {
        let chars: Vec<char> = clean_ext.chars().collect();
        let tail: String = chars[chars.len() - MAX_EXTENSION_BYTES..].iter().collect();
        clean_ext = format!(".{}", tail.trim_matches('.'));
    }

    let without_ext = strip_suffix_once(name, original_ext);
    let mut clean_name = snakecase(without_ext.trim_matches('.'));
    if clean_name.len() < 3 {
        clean_name.push_str(&random_string(RANDOM_SUFFIX_LEN));
    } else if clean_name.len() > MAX_CLEAN_NAME_BYTES {
        clean_name.truncate(MAX_CLEAN_NAME_BYTES);
    }

    format!(
        "{clean_name}_{}{clean_ext}",
        random_string(RANDOM_SUFFIX_LEN)
    )
}

/// Keeps at most `max_bytes` bytes from the end of `name`, without splitting a
/// UTF-8 code point.
fn cut_tail(name: &str, max_bytes: usize) -> &str {
    if name.len() <= max_bytes {
        return name;
    }
    let mut start = name.len() - max_bytes;
    while start < name.len() && !name.is_char_boundary(start) {
        start += 1;
    }
    &name[start..]
}

/// Removes `suffix` from the end of `name` once, if present.
fn strip_suffix_once<'a>(name: &'a str, suffix: &str) -> &'a str {
    if suffix.is_empty() {
        return name;
    }
    match name.strip_suffix(suffix) {
        Some(stripped) => stripped,
        None => name,
    }
}

/// Strips every character not allowed in an extension by PocketBase's
/// `[^\w\.\*\-\+\=\#]+` regex (ASCII word characters plus `.*-+=#`).
fn sanitize_extension(ext: &str) -> String {
    ext.chars()
        .filter(|c| {
            c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '*' | '-' | '+' | '=' | '#')
        })
        .collect()
}

/// Returns `true` when `name` is one of the Windows reserved device names
/// (`CON`, `PRN`, `AUX`, `NUL`, `COM1`-`COM9`, `LPT1`-`LPT9`), ignoring any
/// extension.
///
/// Normalized names always contain a `_<random>` suffix, so Ferrobase cannot
/// generate a reserved name; this helper exists for callers that accept a raw
/// filename from an untrusted source.
pub fn is_windows_reserved_name(name: &str) -> bool {
    let stem = name.split('.').next().unwrap_or_default().trim_end();
    let upper = stem.to_ascii_uppercase();
    if matches!(upper.as_str(), "CON" | "PRN" | "AUX" | "NUL") {
        return true;
    }
    if upper.len() == 4 {
        let (prefix, digit) = upper.split_at(3);
        if matches!(prefix, "COM" | "LPT") && digit.chars().all(|c| ('1'..='9').contains(&c)) {
            return true;
        }
    }
    false
}

/// Validates a single storage path component (`collectionId`, `recordId` or
/// stored filename).
///
/// Rules (all violations return [`StorageError::InvalidName`]):
///
/// - non-empty and at most [`MAX_COMPONENT_BYTES`] bytes;
/// - not `.` or `..`;
/// - no leading dot (blocks `.attrs` sidecars and hidden files);
/// - no `/`, `\` or NUL;
/// - no control characters.
pub fn validate_component(component: &str) -> Result<()> {
    if component.is_empty() {
        return Err(StorageError::InvalidName("empty path component".into()));
    }
    if component.len() > MAX_COMPONENT_BYTES {
        return Err(StorageError::InvalidName(format!(
            "path component is longer than {MAX_COMPONENT_BYTES} bytes"
        )));
    }
    if component == "." || component == ".." {
        return Err(StorageError::InvalidName(format!(
            "path component {component:?} is not allowed"
        )));
    }
    if component.starts_with('.') {
        return Err(StorageError::InvalidName(format!(
            "path component {component:?} must not start with a dot"
        )));
    }
    for c in component.chars() {
        if c == '/' || c == '\\' || c == '\0' || c.is_control() {
            return Err(StorageError::InvalidName(format!(
                "path component {component:?} contains a forbidden character"
            )));
        }
    }
    Ok(())
}

/// Validates a stored filename (a path component that must not collide with
/// the `.attrs` sidecar namespace).
pub fn validate_filename(filename: &str) -> Result<()> {
    validate_component(filename)?;
    if filename.ends_with(crate::ATTRS_EXT) {
        return Err(StorageError::InvalidName(format!(
            "filename {filename:?} uses the reserved {:?} suffix",
            crate::ATTRS_EXT
        )));
    }
    Ok(())
}

/// Validates a full storage key such as `collectionId/recordId/file.png`.
///
/// Keys are always `/`-separated and relative to the storage root. An empty
/// key is rejected, as are absolute paths, `..` segments, repeated separators
/// and trailing separators.
pub fn validate_key(key: &str) -> Result<()> {
    if key.is_empty() {
        return Err(StorageError::InvalidName("empty storage key".into()));
    }
    if key.len() > MAX_KEY_BYTES {
        return Err(StorageError::InvalidName(format!(
            "storage key is longer than {MAX_KEY_BYTES} bytes"
        )));
    }
    if key.starts_with('/') {
        return Err(StorageError::InvalidName(format!(
            "storage key {key:?} must be relative"
        )));
    }
    for component in key.split('/') {
        validate_component(component)?;
    }
    if key.ends_with(crate::ATTRS_EXT) {
        return Err(StorageError::InvalidName(format!(
            "storage key {key:?} uses the reserved {:?} suffix",
            crate::ATTRS_EXT
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Ports `TestFileNameNormalizations` from PocketBase's
    /// `tools/filesystem/file_test.go`. Because the random suffix is
    /// unpredictable, each case is checked with a small matcher.
    fn assert_normalized(original: &str, content: &[u8], check: impl Fn(&str) -> bool) {
        let name = normalize_filename_with_content(original, content);
        assert!(check(&name), "unexpected normalized name {name:?}");
    }

    fn is_rand(s: &str) -> bool {
        s.len() == 10
            && s.chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
    }

    fn parts(name: &str) -> Vec<&str> {
        name.split('_').collect()
    }

    #[test]
    fn normalizes_like_go_reference_cases() {
        // "" -> <rand>_<rand>.txt (extension detected from the "abc" content)
        assert_normalized("", b"abc", |name| {
            let (stem, ext) = name.rsplit_once('.').unwrap();
            let p = parts(stem);
            ext == "txt" && p.len() == 2 && is_rand(p[0]) && is_rand(p[1])
        });

        // ".png"
        assert_normalized(".png", b"abc", |name| {
            let (stem, ext) = name.rsplit_once('.').unwrap();
            let p = parts(stem);
            ext == "png" && p.len() == 2 && is_rand(p[0]) && is_rand(p[1])
        });

        // ".tar.gz"
        assert_normalized(".tar.gz", b"abc", |name| {
            let (stem, ext) = name.rsplit_once('.').unwrap();
            let p = parts(stem);
            ext == "gz" && name.ends_with(".tar.gz") && p.len() == 2
        });

        // "a.tar.gz" -> a<rand10>_<rand10>.tar.gz (short names get a random
        // prefix like in Go)
        assert_normalized("a.tar.gz", b"abc", |name| {
            let stem = name.strip_suffix(".tar.gz").unwrap();
            stem.len() == 22
                && stem.starts_with('a')
                && stem.as_bytes().get(11) == Some(&b'_')
                && is_rand(&stem[1..11])
                && is_rand(&stem[12..])
        });

        // "....abc" -> <rand>_<rand>.abc
        assert_normalized("....abc", b"abc", |name| {
            let (stem, ext) = name.rsplit_once('.').unwrap();
            let p = parts(stem);
            ext == "abc" && p.len() == 2 && is_rand(p[0]) && is_rand(p[1])
        });

        // "a.b.c.?.?.?.2" -> a_b_c_<rand>.2
        assert_normalized("a.b.c.?.?.?.2", b"abc", |name| {
            let (stem, ext) = name.rsplit_once('.').unwrap();
            stem.starts_with("a_b_c_") && is_rand(&stem["a_b_c_".len()..]) && ext == "2"
        });

        // "a.b.c.d.tar.gz" -> a_b_c_d_<rand>.tar.gz
        assert_normalized("a.b.c.d.tar.gz", b"abc", |name| {
            let stem = name.strip_suffix(".tar.gz").unwrap();
            stem.starts_with("a_b_c_d_") && is_rand(&stem["a_b_c_d_".len()..])
        });

        // "abcd" -> abcd_<rand>.txt (content extension)
        assert_normalized("abcd", b"abc", |name| {
            let stem = name.strip_suffix(".txt").unwrap();
            stem.starts_with("abcd_") && is_rand(&stem["abcd_".len()..])
        });

        // ".abcd.123." -> abcd_<rand>.123
        assert_normalized(".abcd.123.", b"abc", |name| {
            let stem = name.strip_suffix(".123").unwrap();
            stem.starts_with("abcd_") && is_rand(&stem["abcd_".len()..])
        });

        // "a  b! c d  . 456" -> a_b_c_d_<rand>.456
        assert_normalized("a  b! c d  . 456", b"abc", |name| {
            let stem = name.strip_suffix(".456").unwrap();
            stem.starts_with("a_b_c_d_") && is_rand(&stem["a_b_c_d_".len()..])
        });

        // Long name: 101 a's + "." + 21 b's -> 100 a's + "_" + rand + "." + 20 b's
        let long_name = format!("{}.{}", "a".repeat(101), "b".repeat(21));
        assert_normalized(&long_name, b"abc", |name| {
            let expected = format!("{}_", "a".repeat(100));
            let stem = name
                .strip_prefix(&expected)
                .unwrap()
                .strip_suffix(&format!(".{}", "b".repeat(20)))
                .unwrap();
            is_rand(stem)
        });

        // Initial 300-byte cut: drops the "abc" prefix and keeps 100 d's.
        let cut_name = format!("abc{}.{}", "d".repeat(290), "b".repeat(9));
        assert_normalized(&cut_name, b"abc", |name| {
            let expected = format!("{}_", "d".repeat(100));
            let stem = name
                .strip_prefix(&expected)
                .unwrap()
                .strip_suffix(&format!(".{}", "b".repeat(9)))
                .unwrap();
            is_rand(stem)
        });
    }

    #[test]
    fn filepath_base_matches_go_on_unix() {
        assert_eq!(filepath_base("../../evil.png"), "evil.png");
        assert_eq!(filepath_base("./evil.png"), "evil.png");
        assert_eq!(filepath_base("a/b/c.tar.gz"), "c.tar.gz");
        assert_eq!(filepath_base("plain.png"), "plain.png");
        assert_eq!(filepath_base("trailing/slash/"), "slash");
        assert_eq!(filepath_base("trailing/slash///"), "slash");
        assert_eq!(filepath_base(""), ".");
        assert_eq!(filepath_base("/"), "/");
        assert_eq!(filepath_base("////"), "/");
        // Go's `filepath.Base` on Unix does not treat `\` as a separator.
        assert_eq!(filepath_base("..\\evil.png"), "..\\evil.png");
    }

    #[test]
    fn normalizes_path_like_names_like_the_multipart_oracle() {
        // `mime/multipart.Part.FileName()` applies `filepath.Base`, so the
        // traversal prefix disappears before normalizeName runs.
        assert_normalized("../../evil.png", b"", |name| {
            let stem = name.strip_suffix(".png").unwrap();
            stem.starts_with("evil_") && is_rand(&stem["evil_".len()..])
        });
        assert_normalized("a/b/c.tar.gz", b"", |name| {
            let stem = name.strip_suffix(".tar.gz").unwrap();
            stem.len() == 22
                && stem.starts_with('c')
                && stem.as_bytes().get(11) == Some(&b'_')
                && is_rand(&stem[1..11])
                && is_rand(&stem[12..])
        });

        // Double extension: the last two dot-separated components become the
        // extension and the short stem gets Go's extra random prefix.
        assert_normalized("a.b.c", b"", |name| {
            let stem = name.strip_suffix(".b.c").unwrap();
            stem.len() == 22
                && stem.starts_with('a')
                && stem.as_bytes().get(11) == Some(&b'_')
                && is_rand(&stem[1..11])
                && is_rand(&stem[12..])
        });

        // Dotfiles: the whole name is treated as the extension, leaving an
        // empty stem (so the random prefix is added).
        for (original, ext) in [(".hidden", ".hidden"), (".png", ".png")] {
            assert_normalized(original, b"", |name| {
                let stem = name.strip_suffix(ext).unwrap();
                let p = parts(stem);
                p.len() == 2 && is_rand(p[0]) && is_rand(p[1])
            });
        }

        // Unicode stems do not survive snake_case, exactly like Go's inflector.
        assert_normalized("测试.png", b"", |name| {
            let stem = name.strip_suffix(".png").unwrap();
            let p = parts(stem);
            p.len() == 2 && is_rand(p[0]) && is_rand(p[1])
        });
        assert_normalized("照片 归档.tar.gz", b"", |name| {
            let stem = name.strip_suffix(".tar.gz").unwrap();
            let p = parts(stem);
            p.len() == 2 && is_rand(p[0]) && is_rand(p[1])
        });

        // A backslash is not a path separator on Unix; the trailing `.png`
        // part still counts as the extension and the leading `..\` is trimmed.
        assert_normalized("..\\evil3.png", b"", |name| {
            let stem = name.strip_suffix(".evil3.png").unwrap();
            let p = parts(stem);
            p.len() == 2 && is_rand(p[0]) && is_rand(p[1])
        });
    }

    #[test]
    fn normalized_names_never_contain_path_separators() {
        for original in [
            "../../evil.png",
            "..%2fevil.png",
            "a/b/c.tar.gz",
            "..\\evil.png",
            "照片/../../x.png",
        ] {
            let name = normalize_filename_with_content(original, b"");
            assert!(!name.contains('/'), "{original:?} -> {name:?}");
            assert!(!name.starts_with('.'), "{original:?} -> {name:?}");
            assert!(!name.contains(".."), "{original:?} -> {name:?}");
        }
    }

    #[test]
    fn always_appends_random_suffix() {
        let a = normalize_filename("photo.png");
        let b = normalize_filename("photo.png");
        assert_ne!(a, b);
        for name in [a, b] {
            let stem = name.strip_suffix(".png").unwrap();
            assert!(stem.starts_with("photo_"));
            assert!(is_rand(&stem["photo_".len()..]));
        }
    }

    #[test]
    fn extracts_double_extensions() {
        assert_eq!(extract_extension("test.txt"), ".txt");
        assert_eq!(extract_extension("test.tar.gz"), ".tar.gz");
        assert_eq!(extract_extension("test.a.tar.gz"), ".tar.gz");
        assert_eq!(extract_extension("noext"), "");
        assert_eq!(extract_extension(".png"), ".png");
    }

    #[test]
    fn snakecases_like_go() {
        assert_eq!(snakecase("myTestDB"), "my_test_db");
        assert_eq!(snakecase("ABBREVIATIONS"), "abbreviations");
        assert_eq!(snakecase("a  b! c d"), "a_b_c_d");
        assert_eq!(snakecase("测试"), "");
    }

    #[test]
    fn detects_windows_reserved_names() {
        assert!(is_windows_reserved_name("CON"));
        assert!(is_windows_reserved_name("con.txt"));
        assert!(is_windows_reserved_name("COM1.log"));
        assert!(is_windows_reserved_name("LPT9"));
        assert!(!is_windows_reserved_name("console.txt"));
        assert!(!is_windows_reserved_name("COM0.txt"));
        assert!(!is_windows_reserved_name("photo_ab12cd34ef.png"));
    }

    #[test]
    fn rejects_unsafe_components() {
        assert!(validate_component("abc_123.png").is_ok());
        assert!(validate_component("").is_err());
        assert!(validate_component(".").is_err());
        assert!(validate_component("..").is_err());
        assert!(validate_component(".hidden").is_err());
        assert!(validate_component("a/b").is_err());
        assert!(validate_component("a\\b").is_err());
        assert!(validate_component("a\nb").is_err());
        assert!(validate_component(&"a".repeat(MAX_COMPONENT_BYTES + 1)).is_err());
    }

    #[test]
    fn rejects_reserved_attrs_filename() {
        assert!(validate_filename("photo_ab12cd34ef.png").is_ok());
        assert!(validate_filename("photo_ab12cd34ef.png.attrs").is_err());
    }

    #[test]
    fn validates_storage_keys() {
        assert!(validate_key("coll123/rec123/photo_ab12cd34ef.png").is_ok());
        assert!(validate_key("").is_err());
        assert!(validate_key("/coll/rec/file.png").is_err());
        assert!(validate_key("coll/../file.png").is_err());
        assert!(validate_key("coll//file.png").is_err());
        assert!(validate_key("coll/rec/file.png/").is_err());
        assert!(validate_key("coll/rec/file.attrs").is_err());
    }
}
