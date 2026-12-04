//! The hook design document, rendered from `docs/hooks/parts/*.md`.
//!
//! It lives in the crate — rather than in a scratch note — so every `rust`
//! block in it is a **doctest**: a design promise that stops compiling fails
//! `cargo test --doc`. That is the only mechanism that keeps the document
//! honest without a human re-reading it.
//!
//! One submodule per part exists so a failing doctest is attributable: the
//! test id is `hook_design::<part>`, not a line number in one merged blob.
//!
//! Conventions for the blocks (review-enforced, not compiler-enforced):
//!
//! * A **runnable example** is a complete program. Setup the reader does not
//!   need to see hides behind `# ` doctest lines.
//! * A **signature sketch** — a type's surface with `;` where bodies would be —
//!   is not a program, so it is fenced `text`. Its accuracy is asserted by
//!   `tests/design_surface.rs`, which checks the real declarations.
//!
//! # Never put `#[test]` in a doctest
//!
//! rustdoc **does not type-check** a doctest that carries `#[test]` or
//! `#[tokio::test]`: it only parses the block's imports and then reports `ok`.
//! Verified on rustc 1.97.1 — `#[test] fn t() { let _x: i32 = "not an int"; }`
//! passes, while the same body without the attribute fails with `E0308`.
//!
//! So a "test" block is a false green: it proves the `use` lines exist and
//! nothing else. Examples here are written as plain programs — `#[tokio::main]`
//! for async ones, and rustdoc's implicit `main` for the rest — so a type error
//! is a real failure. A block that genuinely cannot be linked here (it needs a
//! crate that depends on this one) is fenced `text` and guarded by an
//! integration test elsewhere; say which test in the surrounding prose.

#[doc(hidden)]
pub mod intro;

#[doc(hidden)]
pub mod core_types;

#[doc(hidden)]
pub mod writing_styles;

#[doc(hidden)]
pub mod middleware_config_slots;

#[doc(hidden)]
pub mod metadata_and_selector;

#[doc(hidden)]
pub mod assembly_and_report;

#[doc(hidden)]
pub mod testing;

#[doc(hidden)]
pub mod routes_and_api;

#[doc(hidden)]
pub mod tradeoffs;
