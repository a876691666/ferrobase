//! W20 — differential MIME fixture corpus.
//!
//! `tests/fixtures/mime/` holds one small file per format called out by
//! `docs/REMAINING_ALIGNMENT.md` (W20) plus a few representative anchors, and
//! `expected.json` is the `Content-Type` PocketBase v0.42.3 stores for those
//! bytes. The values were captured with the Go oracle library
//! `github.com/gabriel-vasile/mimetype v1.4.16` (`mimetype.Detect(bytes).String()`),
//! which is exactly what `filesystem.Upload` stores in the `.attrs` sidecar.
//!
//! Regenerate the fixture bytes with `node tools/compat/gen-mime-fixtures.mjs`.
//! Refresh `expected.json` from the Go oracle when the corpus changes. Ferrobase
//! must match every entry: W20 closes the "exotic formats fall back to infer"
//! gap, so `infer` may only answer when `mimetype` has a detector for the same
//! format.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

fn corpus_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/mime")
}

fn expected() -> BTreeMap<String, String> {
    let text = fs::read_to_string(corpus_dir().join("expected.json"))
        .expect("tests/fixtures/mime/expected.json must exist");
    serde_json::from_str(&text).expect("expected.json must be a JSON object")
}

/// Files in the corpus directory that are fixture payloads.
fn fixture_files() -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(corpus_dir())
        .expect("tests/fixtures/mime must exist")
        .flatten()
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_file()))
        .filter_map(|entry| entry.file_name().into_string().ok())
        .filter(|name| name != "expected.json" && name != "README.md" && !name.starts_with('.'))
        .collect();
    names.sort();
    names
}

/// Every corpus payload produces the `Content-Type` PocketBase stores, and the
/// stored value is what the files API serves back for that key.
#[test]
fn stored_content_type_matches_pocketbase_mimetype() {
    let expected = expected();
    let files = fixture_files();
    let mut checked = 0;
    for (name, want) in &expected {
        if name.starts_with('_') {
            continue;
        }
        let path = corpus_dir().join(name);
        let bytes = fs::read(&path)
            .unwrap_or_else(|err| panic!("missing fixture {}: {err}", path.display()));
        let got = ferrobase_files::mime::detect_content_type(&bytes);
        assert_eq!(got, *want, "fixture {name}");
        // `.attrs` content type is served verbatim unless the key's extension
        // has one of Go's manual overrides; no fixture uses one.
        assert_eq!(
            ferrobase_files::mime::serve_content_type(name, &got),
            *want,
            "served Content-Type for {name}"
        );
        checked += 1;
    }

    assert_eq!(
        checked,
        files.len(),
        "expected.json is out of sync with the fixture payloads: {files:?}"
    );
    for name in &files {
        assert!(
            expected.contains_key(name),
            "fixture {name} has no expected.json entry"
        );
    }
}

/// Keeps the corpus honest: every format group the W20 ticket names must stay
/// covered, so a future edit cannot silently reopen one of the deviations.
#[test]
fn corpus_covers_the_documented_exotic_formats() {
    let expected = expected();
    let groups: &[(&str, &[&str])] = &[
        (
            "infer-only formats must fall back like mimetype",
            &[
                "llvm.bc",
                "qcow2.qcow2",
                "x509.der",
                "par2.par2",
                "bzip3.bz3",
                "dsf.dsf",
                "lz4.lz4",
                "compress.Z",
                "opus-packet.opus",
            ],
        ),
        (
            "infer types whose mimetype result differs",
            &["cr2.cr2", "unix-ar.a", "openraster.ora", "ogg-opus.oga"],
        ),
        (
            "OLE2 compound-file subtypes",
            &[
                "ole-msi.msi",
                "ole-msg.msg",
                "ole-pub.pub",
                "ole-doc.doc",
                "ole-xls.xls",
                "ole-ppt.ppt",
                "ole-generic.bin",
                // Directory-entry names without a root CLSID exercise
                // mimetype's stream-name fallbacks.
                "ole-worddocument.bin",
                "ole-book.bin",
                "ole-powerpoint-document.bin",
                "ole-properties-msg.bin",
                // `SummaryInformation` NameOfApplication fallback: short and
                // long property streams, both stream names, the sibling-name
                // scan, and the present-but-unrecognized short-circuit.
                "ole-summary-app-excel.bin",
                "ole-summary-app-installer.bin",
                "ole-doc-summary-app-word.bin",
                "ole-summary-name-fallback.bin",
                "ole-summary-unknown-shortcircuit.bin",
            ],
        ),
        (
            "mimetype XML subtree",
            &[
                "rss.xml",
                "atom.atom",
                "kml.kml",
                "gpx.gpx",
                "xliff.xlf",
                "collada.dae",
                "gml.gml",
                "x3d.x3d",
                "tcx.tcx",
                "amf.amf",
                "threemf.3mf",
                "xfdf.xfdf",
                "owl.owl",
                "cyclonedx-xml.xml",
            ],
        ),
        ("Netpbm", &["pbm.pbm", "pgm.pgm", "ppm.ppm", "pam.pam"]),
        ("RFC 822 and GEDCOM", &["email.eml", "gedcom.ged"]),
        (
            "mimetype JSON subtree",
            &[
                "geojson.geojson",
                "har.har",
                "gltf.gltf",
                "cyclonedx-json.json",
            ],
        ),
    ];
    for (group, required) in groups {
        for name in *required {
            assert!(
                expected.contains_key(*name),
                "{group}: expected.json is missing {name}"
            );
        }
    }
}
