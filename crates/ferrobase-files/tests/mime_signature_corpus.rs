//! W20 — differential binary signature corpus.
//!
//! `tests/fixtures/mime-signatures/corpus.jsonl.gz` pins the exact
//! `mimetype.Detect(bytes).String()` result for every binary MIME type in
//! `mimetype v1.4.16`'s tree, including truncated and mutated magic prefixes.
//! The corpus is replayed on every test run, so a future change to a signature
//! matcher that only Ferrobase (or only Go) accepts fails here instead of
//! silently changing the stored upload type.
//!
//! See `tests/fixtures/mime-signatures/README.md` for the generation recipe.
//! When `MIMETYPE_ORACLE_BIN` is set, the same corpus is replayed through the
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

fn corpus_path() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/mime-signatures/corpus.jsonl.gz")
}

struct Case {
    name: String,
    bytes: Vec<u8>,
    expected: String,
}

fn cases() -> Vec<Case> {
    let file = File::open(corpus_path()).expect("mime-signatures/corpus.jsonl.gz must exist");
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

/// Every corpus case detects exactly what `mimetype v1.4.16` reports.
#[test]
fn binary_signature_corpus_matches_go() {
    let cases = cases();
    assert!(!cases.is_empty(), "the signature corpus must not be empty");

    let mut expected_types = BTreeSet::new();
    let mut failures = Vec::new();
    for case in &cases {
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
        "{} of {} signature cases diverged from mimetype v1.4.16:\n{}",
        failures.len(),
        cases.len(),
        failures.join("\n")
    );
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

/// Gated differential replay: set `MIMETYPE_ORACLE_BIN` to the Go oracle
/// binary (see the fixture README) to compare the whole corpus against Go.
#[test]
fn binary_signature_corpus_matches_go_oracle_when_configured() {
    let Ok(oracle) = std::env::var("MIMETYPE_ORACLE_BIN") else {
        return;
    };
    let cases = cases();

    let mut child = Command::new(&oracle)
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
        "mimetype oracle failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let lines = String::from_utf8(output.stdout).expect("oracle output is UTF-8");
    let oracle_lines: Vec<&str> = lines.lines().collect();
    assert_eq!(oracle_lines.len(), cases.len(), "oracle output length");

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
        "{} of {} corpus labels no longer match the Go oracle:\n{}",
        failures.len(),
        cases.len(),
        failures.join("\n")
    );
}
