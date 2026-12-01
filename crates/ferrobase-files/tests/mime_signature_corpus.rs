//! W20 differential signature corpus (binary and text subtrees).
//!
//! `tests/fixtures/mime-signatures/corpus.jsonl.gz` pins the exact
//! `mimetype.Detect(bytes).String()` result for every binary MIME type in
//! `mimetype v1.4.16`'s tree, including truncated and mutated magic prefixes.
//! `text-corpus.jsonl.gz` does the same for the text subtree (JSON/NDJSON,
//! CSV/TSV, HTML/XML charset declarations, shebang interpreters, ...). Both are
//! replayed on every test run, so a future change to a matcher that only
//! Ferrobase (or only Go) accepts fails here instead of silently changing the
//! stored upload type.
//!
//! See `tests/fixtures/mime-signatures/README.md` for the generation recipe.
//! When `MIMETYPE_ORACLE_BIN` is set, the same corpora are replayed through the
//! Go oracle as a gated differential check.

use std::collections::BTreeSet;
use std::fs::File;
use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::process::{Command, Stdio};

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use flate2::read::GzDecoder;
use serde_json::Value;

fn corpus_path(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/mime-signatures")
        .join(name)
}

struct Case {
    name: String,
    bytes: Vec<u8>,
    expected: String,
}

fn cases(name: &str) -> Vec<Case> {
    let file = File::open(corpus_path(name)).unwrap_or_else(|err| {
        panic!("mime-signatures/{name} must exist: {err}");
    });
    let reader = BufReader::new(GzDecoder::new(file));
    reader
        .lines()
        .map(|line| {
            let line = line.expect("corpus line");
            let value: Value = serde_json::from_str(&line).expect("corpus JSON object");
            let name = value["name"].as_str().expect("corpus name").to_string();
            let b64 = value["b64"].as_str().expect("corpus b64");
            let bytes = STANDARD.decode(b64).expect("corpus base64");
            let expected = value["mime"].as_str().expect("corpus mime").to_string();
            Case {
                name,
                bytes,
                expected,
            }
        })
        .collect()
}

/// Replays one committed corpus through [`ferrobase_files::mime::detect_content_type`].
fn assert_corpus_matches<'a>(name: &str, cases: &'a [Case]) -> BTreeSet<&'a str> {
    assert!(!cases.is_empty(), "{name} must not be empty");

    let mut expected_types = BTreeSet::new();
    let mut failures = Vec::new();
    for case in cases {
        let got = ferrobase_files::mime::detect_content_type(&case.bytes);
        if got != case.expected {
            failures.push(format!(
                "{}: Go {:?}, Ferrobase {got:?}",
                case.name, case.expected
            ));
        }
        expected_types.insert(case.expected.as_str());
    }

    assert!(
        failures.is_empty(),
        "{} of {} {name} cases diverged from mimetype v1.4.16:\n{}",
        failures.len(),
        cases.len(),
        failures.join("\n")
    );
    expected_types
}

/// Every binary corpus case detects exactly what `mimetype v1.4.16` reports.
#[test]
fn binary_signature_corpus_matches_go() {
    let cases = cases("corpus.jsonl.gz");
    let expected_types = assert_corpus_matches("binary", &cases);
    assert_eq!(
        cases.len(),
        6240,
        "the corpus changed; regenerate it instead of editing the expectation"
    );
    assert_eq!(
        expected_types.len(),
        158,
        "the corpus should exercise every unique binary type plus the text fallbacks"
    );
}

/// Every text-subtree corpus case (truncated JSON/NDJSON/CSV/TSV, HTML/XML
/// charset declarations, shebang edge cases) detects exactly what Go reports.
#[test]
fn text_signature_corpus_matches_go() {
    let cases = cases("text-corpus.jsonl.gz");
    let expected_types = assert_corpus_matches("text", &cases);
    assert_eq!(
        cases.len(),
        3148,
        "the corpus changed; regenerate it instead of editing the expectation"
    );
    assert_eq!(
        expected_types.len(),
        58,
        "the text corpus should exercise all text-subtree types"
    );
}

/// Gated differential replay: set `MIMETYPE_ORACLE_BIN` to the Go oracle
/// binary (see the fixture README) to compare the whole corpus against Go.
#[test]
fn signature_corpora_match_go_oracle_when_configured() {
    let Ok(oracle) = std::env::var("MIMETYPE_ORACLE_BIN") else {
        return;
    };
    for name in ["corpus.jsonl.gz", "text-corpus.jsonl.gz"] {
        replay_oracle(&oracle, name, &cases(name));
    }
}

fn replay_oracle(oracle: &str, corpus: &str, cases: &[Case]) {
    let mut child = Command::new(oracle)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap_or_else(|err| panic!("failed to start MIMETYPE_ORACLE_BIN={oracle}: {err}"));
    // Feed stdin from a separate thread: the oracle's stdout pipe fills long
    // before it has consumed the whole corpus, so writing on this thread would
    // deadlock while `wait_with_output` is not reading yet.
    let mut stdin = child.stdin.take().expect("oracle stdin");
    let input: Vec<String> = cases
        .iter()
        .map(|case| {
            serde_json::json!({
                "name": case.name,
                "b64": STANDARD.encode(&case.bytes),
                "mime": case.expected,
            })
            .to_string()
        })
        .collect();
    let writer = std::thread::spawn(move || {
        for line in input {
            writeln!(stdin, "{line}").expect("write corpus to oracle");
        }
    });
    let output = child.wait_with_output().expect("read oracle output");
    writer.join().expect("oracle writer thread");
    assert!(
        output.status.success(),
        "mimetype oracle failed for {corpus}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let lines = String::from_utf8(output.stdout).expect("oracle output is UTF-8");
    let oracle_lines: Vec<&str> = lines.lines().collect();
    assert_eq!(
        oracle_lines.len(),
        cases.len(),
        "oracle output length for {corpus}"
    );

    let mut failures = Vec::new();
    for (case, line) in cases.iter().zip(oracle_lines) {
        let value: Value = serde_json::from_str(line).expect("oracle JSON object");
        let go = value["mime"].as_str().expect("oracle mime");
        if go != case.expected {
            failures.push(format!(
                "{}: committed corpus {:?}, Go oracle {go:?}",
                case.name, case.expected
            ));
        }
    }
    assert!(
        failures.is_empty(),
        "{} of {} {corpus} labels no longer match the Go oracle:\n{}",
        failures.len(),
        cases.len(),
        failures.join("\n")
    );
}
