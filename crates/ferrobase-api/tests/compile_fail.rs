//! Compile-fail tests for the attribute macros.
//!
//! A macro's "must reject" rules are as much part of its contract as its
//! success cases, and a normal test cannot express them: the wrong shape does
//! not fail, it compiles. `trybuild` runs each fixture through rustc and diffs
//! the diagnostics.

#[test]
fn rejected_shapes_stay_rejected() {
    let t = trybuild::TestCases::new();
    t.compile_fail("tests/ui/*.rs");
}
