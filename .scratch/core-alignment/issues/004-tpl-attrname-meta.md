---
id: TPL-B1
title: Block dynamic attribute names and meta-content URL injection
status: ready
blocked_by: []
scope: crates/ferrobase-template/src/render.rs
---

## Goal
Go oracle vectors:
- `<div {{.K}}="x">` with `K="class onload"` -> #ZgotmplZ / safe rejection.
- `<meta content="0; url={{.X}}">` with `javascript:alert(1)` -> #ZgotmplZ.
Implement attr-name filtering and meta-content URL context; do not build a full parser.

## Acceptance
- Both Go vectors byte-match in tests; existing 82 template tests pass.
- Full workspace + clippy/fmt green.
