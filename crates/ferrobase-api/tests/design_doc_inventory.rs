//! Inventory guard for the hook design document.
//!
//! `docs/hooks/parts/*.md` is not ordinary prose: `crates/ferrobase-api/src/hook_design/`
//! pulls every part in with `#![doc = include_str!(...)]`, so each ` ```rust `
//! fence becomes a doctest and a design promise that stops compiling fails
//! `cargo test -p ferrobase-api --doc`. That mechanism is the only thing keeping
//! the document honest without a human re-reading it.
//!
//! It has one blind spot, and this file is the tripwire for it. Converting a
//! `rust` fence to ` ```text ` makes the failing example stop failing: the
//! doctest disappears, the rest of the suite stays green, and the document
//! rots exactly where it used to be right. That is not hypothetical — examples
//! were demoted to `text` in the past to get a green run.
//!
//! So this test reads the markdown **directly** and compares the fence
//! inventory against [`EXPECTED`]. It deliberately does not depend on
//! `include_str!` order or on doctest execution: a doctest cannot observe how
//! many sibling doctests should exist, which is precisely the number that
//! changes silently.
//!
//! # The table is an audited decision, not a discovered number
//!
//! Every count below was reviewed against the example its fence carries. It is
//! a record of **what shape the document is supposed to have**, not a cache of
//! whatever the files happen to contain. Editing it therefore has to be
//! deliberate:
//!
//! * Raising a `rust` count is normal — a `text` sketch grew into a runnable
//!   example, or a new example was added.
//! * Lowering a `rust` count is a **contract change**: it says the document
//!   decided it no longer needs to prove that example. It needs a reason in
//!   the commit message, and normally a replacement guard in
//!   `tests/design_surface.rs`, because the `text` fence asserts nothing by
//!   itself.
//! * "The test was red, so I updated the number" is not a reason. It is the
//!   regression this file exists to catch.
//!
//! Run it alone with:
//!
//! ```text
//! cargo test -p ferrobase-api --test design_doc_inventory
//! ```

use std::fmt::Write as _;
use std::path::{Path, PathBuf};

/// One part of the hook design document, audited to the fence counts it holds.
///
/// `file` is the name relative to `docs/hooks/parts/`, which is also the name
/// the failure message quotes — the part is identified the way a reader would
/// identify it, not by an index into this slice.
struct Part {
    /// A part file. It is listed even when it holds no fence: see [`EXPECTED`].
    file: &'static str,
    /// ` ```rust ` fences. Each one is a doctest: compiled **and** run.
    rust: usize,
    /// ` ```rust,no_run ` fences. Compiled, not run — for a program that
    /// cannot be executed in a doctest (a server that blocks).
    no_run: usize,
    /// ` ```text ` fences. Not compiled at all: signature sketches, program
    /// output, and anything whose accuracy is guarded elsewhere.
    text: usize,
}

/// The audited shape of `docs/hooks/parts/*.md`, counted 2026-12-04.
///
/// Totals: 21 `rust` + 1 `rust,no_run` = [`RUST_DOCTEST_BUDGET`] doctests, and
/// 17 `text` fences that compile nothing.
///
/// `00-intro.md` and `08-tradeoffs.md` are prose-only today, but they are rows
/// with zero counts on purpose: the table is the **complete** list of part
/// files, so adding or deleting one cannot slip past a missing row. A part with
/// no fences still belongs to the document and still has a `include_str!` entry
/// in `src/hook_design/`.
///
/// Editing a row means claiming the document changed shape on purpose. Read the
/// module doc before doing it.
const EXPECTED: &[Part] = &[
    Part {
        file: "00-intro.md",
        rust: 0,
        no_run: 0,
        text: 0,
    },
    Part {
        file: "01-core-types.md",
        rust: 0,
        no_run: 0,
        text: 2,
    },
    Part {
        file: "02-writing-styles.md",
        rust: 5,
        no_run: 0,
        text: 0,
    },
    Part {
        file: "03-middleware-config-slots.md",
        rust: 4,
        no_run: 0,
        text: 0,
    },
    Part {
        file: "04-metadata-and-selector.md",
        rust: 3,
        no_run: 0,
        text: 6,
    },
    Part {
        file: "05-assembly-and-report.md",
        rust: 1,
        no_run: 1,
        text: 4,
    },
    Part {
        file: "06-testing.md",
        rust: 3,
        no_run: 0,
        text: 2,
    },
    Part {
        file: "07-routes-and-api.md",
        rust: 5,
        no_run: 0,
        // 4 since `InstallCtx::install_routes_module` was documented: its
        // signature is a sketch (`pub fn ... -> usize;`), so it cannot compile
        // as a doctest and `text` is the correct fence. Recorded deliberately —
        // this is exactly the edit the assertion exists to make noisy.
        text: 4,
    },
    Part {
        file: "08-tradeoffs.md",
        rust: 0,
        no_run: 0,
        text: 0,
    },
];

/// How many doctests `cargo test -p ferrobase-api --doc` collects from
/// `hook_design::*`: every `rust` and `rust,no_run` fence in the parts.
///
/// `text` fences contribute zero. That asymmetry is the whole failure mode —
/// demoting one fence lowers this number without turning any test red, unless
/// something asserts the number.
const RUST_DOCTEST_BUDGET: usize = 22;

/// The three fence kinds the table counts.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Rust,
    NoRun,
    Text,
}

impl Kind {
    /// Classifies a fence's info string, or returns `None` for anything the
    /// table does not count.
    ///
    /// The match is exact on purpose: `rust,ignore` and `rust,compile_fail` are
    /// different things from `rust` (the first is never run, the second is
    /// expected to fail), so silently folding them into `rust` would hide the
    /// change of meaning as well as the count.
    fn parse(info: &str) -> Option<Self> {
        match info {
            "rust" => Some(Self::Rust),
            "rust,no_run" => Some(Self::NoRun),
            "text" => Some(Self::Text),
            _ => None,
        }
    }
}

/// An opening fence, kept with its line so a failure can point at it.
struct Fence {
    /// 1-based line number of the opening fence.
    line: usize,
    /// The info string, trimmed: `rust`, `rust,no_run`, `text`, or `""` for a
    /// fence opened with no info string.
    kind: String,
}

/// What one markdown file contains.
struct Inventory {
    fences: Vec<Fence>,
    /// Line of a fence that is still open at end of file, if any.
    unclosed_at: Option<usize>,
}

/// Counts the fences in `markdown`, tracking open/closed state.
///
/// A hand-rolled scan rather than a regex because fence nesting is stateful: a
/// ` ``` ` on a line is an opener when outside a fence and a closer when inside
/// one, and getting that backwards would count closers as fences. Only the
/// opener's info string is kept.
fn scan(markdown: &str) -> Inventory {
    let mut fences = Vec::new();
    let mut open_at: Option<usize> = None;

    for (index, raw) in markdown.lines().enumerate() {
        let line = raw.trim_end();
        let number = index + 1;

        if open_at.is_some() {
            if line == "```" {
                open_at = None;
            }
            continue;
        }

        let Some(rest) = line.strip_prefix("```") else {
            continue;
        };
        open_at = Some(number);
        fences.push(Fence {
            line: number,
            kind: rest.trim().to_owned(),
        });
    }

    Inventory {
        fences,
        unclosed_at: open_at,
    }
}

/// Fence counts per kind.
#[derive(Default)]
struct Counts {
    rust: usize,
    no_run: usize,
    text: usize,
}

fn counts(inventory: &Inventory) -> Counts {
    let mut counts = Counts::default();
    for fence in &inventory.fences {
        match Kind::parse(&fence.kind) {
            Some(Kind::Rust) => counts.rust += 1,
            Some(Kind::NoRun) => counts.no_run += 1,
            Some(Kind::Text) => counts.text += 1,
            // Unclassified fences are reported by
            // `every_fence_is_one_of_the_counted_kinds`; leaving them out here
            // is what makes a `rust,ignore` show up as a lower `rust` count.
            None => {}
        }
    }
    counts
}

fn parts_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .join("docs/hooks/parts")
}

fn read_part(file: &str) -> String {
    let path = parts_dir().join(file);
    std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()))
}

/// The `.md` files actually present in `docs/hooks/parts/`, sorted.
fn part_files_on_disk() -> Vec<String> {
    let dir = parts_dir();
    let mut found: Vec<String> = std::fs::read_dir(&dir)
        .unwrap_or_else(|e| panic!("read {}: {e}", dir.display()))
        .flatten()
        .filter_map(|entry| {
            let path = entry.path();
            let is_markdown = path.extension().is_some_and(|ext| ext == "md");
            is_markdown.then(|| {
                path.file_name()
                    .expect("a directory entry has a name")
                    .to_string_lossy()
                    .into_owned()
            })
        })
        .collect();
    found.sort();
    found
}

/// Fails when the directory and [`EXPECTED`] disagree about which parts exist.
///
/// A part file that nobody lists is a **doctest budget change with no review**:
/// its fences are not in the table, so nothing notices them, and if it is also
/// wired into `src/hook_design/` its doctests silently join the suite. A part
/// that vanished takes its doctests with it. Either way the fix is a table
/// edit, not a shrug.
fn assert_directory_matches_table() {
    let found = part_files_on_disk();
    let expected: Vec<String> = EXPECTED.iter().map(|part| part.file.to_owned()).collect();

    let unlisted: Vec<&String> = found
        .iter()
        .filter(|file| !expected.contains(file))
        .collect();
    let missing: Vec<&String> = expected
        .iter()
        .filter(|file| !found.contains(file))
        .collect();

    assert!(
        unlisted.is_empty() && missing.is_empty(),
        "docs/hooks/parts and EXPECTED list different parts.\n  \
         present on disk but absent from the table: {unlisted:?}\n  \
         in the table but absent from disk: {missing:?}\n\n\
         The table is the complete inventory of the document's parts, including \
         prose-only parts with zero fences.\n  \
         * A new part must be added to EXPECTED with the counts it is audited \
         to have, and to src/hook_design/ (otherwise its `rust` fences are \
         never compiled).\n  \
         * A deleted part must have its row removed, and the commit message \
         must say which doctests went with it.\n\n\
         Neither edit is a formality: both change how many examples the \
         document proves."
    );
}

/// The guard the whole file exists for: fences still match the audited shape.
///
/// Today every `rust` fence in the parts is a passing doctest. If one is
/// demoted to `text`, the doctest vanishes and `cargo test --doc` says nothing,
/// because there is no test that "should have existed". This one counts the
/// fences, so the demotion is a red test that names the part — which is the
/// only moment a reviewer can still object.
#[test]
fn the_fence_inventory_matches_the_audited_table() {
    // A new or deleted part file also has to fail here, not only in the
    // dedicated test below: someone running this one by name must still see it.
    assert_directory_matches_table();

    let mut failures = Vec::new();

    for part in EXPECTED {
        let markdown = read_part(part.file);
        let inventory = scan(&markdown);
        let actual = counts(&inventory);

        let mut drift = String::new();
        let rows = [
            ("rust", part.rust, actual.rust),
            ("rust,no_run", part.no_run, actual.no_run),
            ("text", part.text, actual.text),
        ];
        for (kind, expected, found) in rows {
            if expected == found {
                continue;
            }
            writeln!(
                drift,
                "  `{kind}` fences: expected {expected}, found {found}"
            )
            .expect("writing to a String cannot fail");
        }
        if drift.is_empty() {
            continue;
        }

        // When `text` grew, the demoted fences are the suspects. Their line
        // numbers turn "somewhere in this part" into an exact edit to revert.
        if actual.text > part.text {
            let lines: Vec<String> = inventory
                .fences
                .iter()
                .filter(|fence| Kind::parse(&fence.kind) == Some(Kind::Text))
                .map(|fence| fence.line.to_string())
                .collect();
            writeln!(
                drift,
                "  `text` fences are at line(s) {} — one of these is likely the \
                 demoted example",
                lines.join(", ")
            )
            .expect("writing to a String cannot fail");
        }

        failures.push(format!("docs/hooks/parts/{}\n{drift}", part.file));
    }

    assert!(
        failures.is_empty(),
        "the fence inventory of the hook design document no longer matches the \
         audited table.\n\n{}\n\n\
         EXPECTED in crates/ferrobase-api/tests/design_doc_inventory.rs records \
         an audited decision about the document's shape, not a number to adjust \
         until the suite is green.\n\n\
         What to do:\n  \
         1. Restore the example. If a `rust` fence became `text` because its \
         doctest broke, fix the example — or the API it describes — instead. \
         That failing doctest is the only thing keeping the document honest; \
         converting the fence silences the one signal that the document and the \
         code disagree. A `text` fence is legitimate only for a non-program (a \
         signature sketch, program output), and then it needs a guard in \
         tests/design_surface.rs, because `text` asserts nothing by itself.\n  \
         2. Only if the document's shape changed on purpose, update EXPECTED \
         and state the reason in the commit message — which example is no \
         longer proved, and what proves it instead. \"The test was red\" is not \
         a reason: it is the regression this file exists to catch.",
        failures.join("\n\n")
    );
}

/// The table and the directory must agree, on their own.
///
/// Split from the count check so the failure is attributable: when a part is
/// added or removed, this test says so directly instead of the count test
/// failing with a confusing "missing file" read error.
#[test]
fn the_parts_directory_and_the_table_name_the_same_files() {
    assert_directory_matches_table();
}

/// Every fence must be one of the three kinds the table counts.
///
/// A fourth kind makes the counts drift without naming it: a `rust,ignore`
/// fence is still a fence, still in the document, and still invisible to both
/// the table and `cargo test --doc` (rustdoc lists it as `ignored`, not as a
/// pass). An unclosed fence swallows everything after it, which would hide
/// every later example in the part. Both are failures with an exact line
/// number here, rather than a count that quietly stops matching.
#[test]
fn every_fence_is_one_of_the_counted_kinds() {
    let mut problems = Vec::new();

    for part in EXPECTED {
        let markdown = read_part(part.file);
        let inventory = scan(&markdown);

        if let Some(line) = inventory.unclosed_at {
            problems.push(format!(
                "{}:{line}: this fence is never closed, so every later example \
                 in the part is swallowed",
                part.file
            ));
        }

        for fence in &inventory.fences {
            if Kind::parse(&fence.kind).is_some() {
                continue;
            }
            let shown = if fence.kind.is_empty() {
                "(no info string)".to_owned()
            } else {
                format!("`{}`", fence.kind)
            };
            problems.push(format!(
                "{}:{}: fence kind {shown} is not counted by the table",
                part.file, fence.line
            ));
        }
    }

    assert!(
        problems.is_empty(),
        "every fence in docs/hooks/parts must be `rust`, `rust,no_run` or `text`, \
         because those are the three kinds EXPECTED counts:\n  {}\n\n\
         The fence still has to be classified even if it is not a doctest. A \
         new legitimate kind means teaching `Kind::parse` and the table about \
         it — and saying what that kind proves. An unlabeled fence is treated \
         by rustdoc as `rust`, so label it explicitly.",
        problems.join("\n  ")
    );
}

/// Every part must reach rustdoc through exactly one `include_str!`.
///
/// Counting fences in a file that is never included is a green light with no
/// test behind it: the table would still match, while `cargo test --doc` lost
/// every doctest in that part. The document's path into the crate is the
/// mechanism the whole design rests on, so it is checked rather than assumed.
/// This asserts only that each part is included **once**, not the order of the
/// declarations — order is not load-bearing.
#[test]
fn every_part_is_included_into_the_crate() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/hook_design");
    let mut includes: Vec<(String, String, usize)> = Vec::new();

    let entries = std::fs::read_dir(&dir).unwrap_or_else(|e| panic!("read {}: {e}", dir.display()));
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().is_none_or(|ext| ext != "rs") {
            continue;
        }
        let source = std::fs::read_to_string(&path)
            .unwrap_or_else(|e| panic!("read {}: {e}", path.display()));
        let mut block_comment_depth: usize = 0;
        for (index, line) in source.lines().enumerate() {
            // Commenting an include out is the natural way to silence a red
            // doctest, and it would keep this scan green while every doctest in
            // that part vanishes. Only a line whose code part carries the macro
            // counts.
            // Track `/* */` nesting so a line that merely *looks* like the
            // attribute inside a block comment does not count.
            let mut code = String::new();
            {
                let mut rest = line;
                let mut in_block = block_comment_depth > 0;
                loop {
                    if in_block {
                        match rest.find("*/") {
                            Some(end) => {
                                block_comment_depth -= 1;
                                in_block = false;
                                rest = &rest[end + 2..];
                            }
                            None => break,
                        }
                    } else {
                        match (rest.find("//"), rest.find("/*")) {
                            (Some(line_end), _) => {
                                code.push_str(&rest[..line_end]);
                                break;
                            }
                            (None, Some(open)) => {
                                code.push_str(&rest[..open]);
                                block_comment_depth += 1;
                                in_block = true;
                                rest = &rest[open + 2..];
                            }
                            (None, None) => {
                                code.push_str(rest);
                                break;
                            }
                        }
                    }
                }
            }
            let code = code.as_str();
            // Match the *doc attribute* shape, not any `include_str!`: a block
            // comment (`/* #![doc = include_str!(..)] */`) or a plain
            // `const X: &str = include_str!(..)` would otherwise satisfy this
            // scan while contributing no doctest at all.
            let compact: String = code.chars().filter(|c| !c.is_whitespace()).collect();
            if !compact.starts_with("#![doc=include_str!(") {
                continue;
            }
            // The first quoted segment of an `include_str!` call is its path.
            let Some(opening) = line.find('"') else {
                continue;
            };
            let rest = &line[opening + 1..];
            let Some(closing) = rest.find('"') else {
                continue;
            };
            let target = &rest[..closing];
            let basename = target.rsplit('/').next().unwrap_or(target).to_owned();
            includes.push((basename, path.display().to_string(), index + 1));
        }
    }

    let mut problems = Vec::new();
    for part in EXPECTED {
        let hits: Vec<&(String, String, usize)> = includes
            .iter()
            .filter(|(basename, _, _)| basename == part.file)
            .collect();
        match hits.len() {
            1 => {}
            0 => problems.push(format!(
                "{} is not included anywhere under src/hook_design/, so none of \
                 its fences are doctests",
                part.file
            )),
            n => problems.push(format!(
                "{} is included {n} times ({}), so its doctests are collected \
                 {n} times",
                part.file,
                hits.iter()
                    .map(|(_, file, line)| format!("{file}:{line}"))
                    .collect::<Vec<_>>()
                    .join(", ")
            )),
        }
    }
    for (basename, file, line) in &includes {
        if !EXPECTED.iter().any(|part| part.file == basename) {
            problems.push(format!(
                "{file}:{line} includes `{basename}`, which is not a row in \
                 EXPECTED"
            ));
        }
    }

    assert!(
        problems.is_empty(),
        "the parts and the crate's `include_str!` wiring disagree:\n  {}\n\n\
         Each part gets exactly one `#[doc(hidden)] pub mod` in \
         src/hook_design/mod.rs and one `#![doc = include_str!(...)]` in its \
         own file. Deleting either removes the part's doctests without changing \
         a single fence, so the count table would stay green. If the mechanism \
         is changing shape on purpose, update the table, this check and \
         src/hook_design/ together.",
        problems.join("\n  ")
    );
}

/// The countable total: 22 compiling examples, the number a reviewer compares
/// against `cargo test -p ferrobase-api --doc`.
///
/// The per-part check above is the precise one; this is the headline number
/// from the ticket, asserted against the files as they are on disk. It fails if
/// someone lowers the table to match a demotion **and** forgets the budget —
/// two numbers that must move together cannot drift apart silently.
#[test]
fn the_rust_doctest_budget_is_the_audited_total() {
    let table_total: usize = EXPECTED.iter().map(|part| part.rust + part.no_run).sum();
    assert_eq!(
        table_total, RUST_DOCTEST_BUDGET,
        "EXPECTED sums to {table_total} doctests but RUST_DOCTEST_BUDGET says \
         {RUST_DOCTEST_BUDGET}; update both together or neither"
    );

    let on_disk: usize = EXPECTED
        .iter()
        .map(|part| {
            let counts = counts(&scan(&read_part(part.file)));
            counts.rust + counts.no_run
        })
        .sum();
    assert_eq!(
        on_disk, RUST_DOCTEST_BUDGET,
        "docs/hooks/parts currently hold {on_disk} fences that \
         `cargo test -p ferrobase-api --doc` turns into doctests, but this \
         repository is audited at {RUST_DOCTEST_BUDGET}. A drop means an \
         example stopped being compiled — restore it, or make the change \
         deliberately and record why."
    );
}
