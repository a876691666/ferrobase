//! PocketBase's generated `types.d.ts` TypeScript declarations.
//!
//! PocketBase's `jsvm` plugin ships a pregenerated declaration file and
//! refreshes `pb_data/types.d.ts` on every bootstrap
//! (`plugins/jsvm/jsvm.go:refreshTypesFile`). The file is part of `pb_data`, so
//! it is included verbatim in every backup archive. Ferrobase has no goja
//! runtime, but the file is part of the on-disk contract: editors reference it
//! from `pb_hooks`, and backups are expected to contain it.
//!
//! The embedded [`CONTENTS`] is a byte-for-byte copy of the file PocketBase
//! v0.42.3 (`022d53e`) embeds, including its leading `// <unix timestamp>`
//! generation line. Bootstrap therefore reproduces Go's file exactly instead
//! of regenerating declarations from a different API surface.

use std::io;
use std::path::{Path, PathBuf};

/// File name inside the data directory.
pub const FILE_NAME: &str = "types.d.ts";

/// The verbatim upstream declaration file.
pub const CONTENTS: &[u8] = include_bytes!("../assets/types.d.ts");

/// Length of the leading `// <10 digit timestamp>` marker (without the newline).
///
/// Go compares exactly these bytes to decide whether the existing file is up to
/// date (`refreshTypesFile` reads a fixed 13-byte prefix).
const TIMESTAMP_PREFIX_LEN: usize = 13;

/// Writes the embedded declarations into `data_dir` when needed.
///
/// Mirrors Go's `refreshTypesFile`:
///
/// - the directory is created when missing;
/// - an existing file whose first 13 bytes match the embedded timestamp line is
///   left untouched (so bootstrap does not churn its mtime);
/// - anything else is overwritten with the embedded content and mode `0644`.
///
/// Returns `true` when the file was (re)written.
///
/// # Errors
///
/// Propagates filesystem errors from creating the directory or writing the
/// file. Callers treat them as a warning, like PocketBase does.
pub fn refresh(data_dir: &Path) -> io::Result<bool> {
    let path = data_dir.join(FILE_NAME);
    if file_is_current(&path) {
        return Ok(false);
    }
    std::fs::create_dir_all(data_dir)?;
    write_file(&path)?;
    Ok(true)
}

/// Returns the path of the declaration file inside `data_dir`.
#[must_use]
pub fn path(data_dir: &Path) -> PathBuf {
    data_dir.join(FILE_NAME)
}

/// Returns `true` when `path` already starts with the embedded timestamp line.
fn file_is_current(path: &Path) -> bool {
    let Ok(existing) = std::fs::read(path) else {
        return false;
    };
    existing.len() >= TIMESTAMP_PREFIX_LEN
        && CONTENTS.len() >= TIMESTAMP_PREFIX_LEN
        && existing[..TIMESTAMP_PREFIX_LEN] == CONTENTS[..TIMESTAMP_PREFIX_LEN]
}

/// Writes `CONTENTS` with Unix mode `0644`.
fn write_file(path: &Path) -> io::Result<()> {
    std::fs::write(path, CONTENTS)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o644))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Unique scratch directory removed by the caller.
    fn scratch(label: &str) -> PathBuf {
        std::env::temp_dir().join(format!(
            "ferrobase-types-{label}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ))
    }

    #[test]
    fn embedded_file_matches_the_go_layout() {
        // Go's file: "// " + 10 digits + "\n" then the generated header.
        assert!(CONTENTS.len() > 800_000);
        assert!(CONTENTS.starts_with(b"// "));
        assert_eq!(CONTENTS[TIMESTAMP_PREFIX_LEN], b'\n');
        assert!(CONTENTS[TIMESTAMP_PREFIX_LEN + 1..].starts_with(b"// GENERATED CODE"));
    }

    #[test]
    fn refresh_writes_then_skips_an_up_to_date_file() {
        let dir = scratch("current");
        let _ = std::fs::remove_dir_all(&dir);
        let target = path(&dir);

        assert!(refresh(&dir).unwrap(), "first bootstrap writes");
        assert_eq!(std::fs::read(&target).unwrap(), CONTENTS);
        assert!(!refresh(&dir).unwrap(), "second bootstrap is a no-op");

        // A file with a different generation timestamp is rewritten.
        let mut stale = CONTENTS.to_vec();
        stale[3..13].copy_from_slice(b"0000000000");
        std::fs::write(&target, &stale).unwrap();
        assert!(refresh(&dir).unwrap(), "stale file is replaced");
        assert_eq!(std::fs::read(&target).unwrap(), CONTENTS);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn refresh_creates_a_missing_directory() {
        let dir = scratch("missing");
        let _ = std::fs::remove_dir_all(&dir);
        let nested = dir.join("pb_data");
        assert!(refresh(&nested).unwrap());
        assert!(nested.join(FILE_NAME).is_file());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
