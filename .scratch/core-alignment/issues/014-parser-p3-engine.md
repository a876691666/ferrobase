---
id: PARSER-P3E
title: Build load-time escape engine (escape.rs) without wiring
status: ready
blocked_by: []
scope: crates/ferrobase-template/src/escape.rs
---

## Goal
Implement the Go escape.go pass over the parsed AST in a new module:
- text rewriting (`escape_text`: `<` -> `&lt;`, delete HTML comments, JS/CSS block comments -> space, strip JS line comments, defang `<!--`/`<script`/`</script` in JS literals);
- action rewriting: `escape_action`, `ensure_pipeline_contains`, `join`, `nudge`, `mangle`; select `Vec<Escaper>` via P1 context/transition and P2 escapers;
- end-context validation, branch join, error codes.
Unit-test against the P0 corpus where possible; do NOT edit render.rs/registry.rs/error.rs.

## Acceptance
- Engine module compiles + unit vectors; no Renderer wiring.
- Exact Go escaper choices for text/attr/url/js/css/rcdata/srcset/meta/comments.
- Report remaining P4 (template calls/fixed point) explicitly.
