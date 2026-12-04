//! Structural checks over `manifest.json`.
//!
//! These run without booting the app: they cover the index itself. Every row
//! must be attributable (source and license), the status vocabulary is closed,
//! and an AGPL source never carries quoted Go code. The two counting tests are
//! `#[ignore]`d until the scenario tickets fill the manifest — they are the
//! acceptance check for the finished corpus, not for the skeleton.

use std::ffi::OsStr;
use std::fs;
use std::path::{Path, PathBuf};

use serde_json::Value;

/// The only legal values of the `status` column.
const STATUSES: [&str; 4] = ["aligned", "boundary", "implement-API", "product-boundary"];

/// Columns every entry must carry (see `README.md`).
const ENTRY_COLUMNS: [&str; 4] = ["id", "group", "provenance", "status"];

/// Columns every `source` object must carry (see `README.md`).
const SOURCE_COLUMNS: [&str; 7] = [
    "repo",
    "url",
    "commit",
    "license",
    "path",
    "lines",
    "api_generation",
];

/// The corpus acceptance target: at least this many `aligned` scenarios.
const ALIGNED_TARGET: usize = 100;

fn corpus_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).to_path_buf()
}

fn manifest() -> Value {
    let path = corpus_root().join("manifest.json");
    let text = fs::read_to_string(&path)
        .unwrap_or_else(|error| panic!("read {}: {error}", path.display()));
    serde_json::from_str(&text)
        .unwrap_or_else(|error| panic!("parse {} as JSON: {error}", path.display()))
}

fn entries() -> Vec<Value> {
    manifest()
        .get("entries")
        .and_then(Value::as_array)
        .cloned()
        .expect("manifest.json must be an object with an `entries` array")
}

fn column<'a>(entry: &'a Value, name: &str) -> Option<&'a str> {
    entry
        .get(name)
        .and_then(Value::as_str)
        .filter(|value| !value.trim().is_empty())
}

fn is_agpl(entry: &Value) -> bool {
    column(entry, "license").is_some_and(|license| license.to_ascii_uppercase().contains("AGPL"))
}

fn aligned_entries() -> Vec<Value> {
    entries()
        .into_iter()
        .filter(|entry| column(entry, "status") == Some("aligned"))
        .collect()
}

/// Every `.rs` file under `src/scenarios`, paired with its text.
fn scenario_sources() -> Vec<(PathBuf, String)> {
    let root = corpus_root().join("src").join("scenarios");
    let mut paths = Vec::new();
    collect_rust_files(&root, &mut paths);
    paths
        .into_iter()
        .map(|path| {
            let text = fs::read_to_string(&path)
                .unwrap_or_else(|error| panic!("read {}: {error}", path.display()));
            (path, text)
        })
        .collect()
}

fn collect_rust_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let entries =
        fs::read_dir(dir).unwrap_or_else(|error| panic!("read {}: {error}", dir.display()));
    for entry in entries {
        let path = entry.expect("read a scenarios directory entry").path();
        if path.is_dir() {
            collect_rust_files(&path, out);
        } else if path.extension() == Some(OsStr::new("rs")) {
            out.push(path);
        }
    }
}

#[test]
fn every_entry_declares_source_license_and_status() {
    for (index, entry) in entries().iter().enumerate() {
        for name in ENTRY_COLUMNS {
            assert!(
                column(entry, name).is_some(),
                "manifest entry #{index} is missing a non-empty `{name}`"
            );
        }
        let provenance = column(entry, "provenance").expect("checked above");
        assert!(
            ["ecosystem", "spec"].contains(&provenance),
            "manifest entry #{index} has provenance {provenance:?}"
        );
        let status = column(entry, "status").expect("checked above");
        assert!(
            STATUSES.contains(&status),
            "manifest entry #{index} has status {status:?}, expected one of {STATUSES:?}"
        );

        let source = entry
            .get("source")
            .and_then(Value::as_object)
            .filter(|source| !source.is_empty())
            .unwrap_or_else(|| {
                panic!("manifest entry #{index} `source` must be a non-empty object")
            });
        for name in SOURCE_COLUMNS {
            assert!(
                source.contains_key(name),
                "manifest entry #{index} `source` is missing `{name}`"
            );
        }
        for name in ["repo", "url", "commit", "license", "path", "api_generation"] {
            assert!(
                source
                    .get(name)
                    .and_then(Value::as_str)
                    .is_some_and(|value| !value.trim().is_empty()),
                "manifest entry #{index} `source.{name}` must be a non-empty string"
            );
        }
        assert!(
            source
                .get("lines")
                .is_some_and(|lines| lines.is_string() || lines.is_u64()),
            "manifest entry #{index} `source.lines` must be a line range string or a line count"
        );
    }
}

#[test]
fn agpl_entries_carry_no_quoted_go_code() {
    for (index, entry) in entries().iter().enumerate() {
        if !is_agpl(entry) {
            continue;
        }
        assert!(
            entry.get("go_snippet").is_none(),
            "manifest entry #{index} is AGPL and must carry a behaviour note, never a go_snippet"
        );
    }
}

#[test]
fn aligned_count_meets_target() {
    let aligned = aligned_entries().len();
    assert!(
        aligned >= ALIGNED_TARGET,
        "corpus has {aligned} aligned scenarios, target is {ALIGNED_TARGET}"
    );
}

#[test]
fn every_aligned_scenario_id_exists_in_src() {
    let sources = scenario_sources();
    for entry in aligned_entries() {
        let id = column(&entry, "id").expect("aligned entries carry an id");
        let marker = format!("// id: {id}");
        let declaration = format!("fn {id}(");
        let found = sources.iter().any(|(path, text)| {
            path.file_stem() == Some(OsStr::new(id))
                || text.contains(&marker)
                || text.contains(&declaration)
        });
        assert!(
            found,
            "aligned scenario `{id}` has no `// id: {id}` marker under src/scenarios"
        );
    }
}
