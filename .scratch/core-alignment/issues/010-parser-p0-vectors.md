---
id: PARSER-P0
title: Go contextual template vector corpus + harness
status: ready
blocked_by: []
scope: tools/context-vectors/, crates/ferrobase-template/tests/
---

## Goal
Generate a dependency-free JSON corpus from Go html/template (target 250 cases)
and a Rust test harness that compares exact bytes or EscapeCode. This is P0 of
docs/rfc/0005-template-context-parser.md; no production render changes.

## Acceptance
- Tool documented and runnable; corpus committed.
- Harness fails on current known gaps and is wired for future P1/P2.
- No full-workspace changes beyond tests/tools; fmt/clippy green.
