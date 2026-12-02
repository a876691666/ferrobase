---
id: PARSER-P3W
title: Wire escape engine into Html render and delete runtime tracker
status: blocked
blocked_by: [PARSER-P3E, TPL-B3, TPL-B4]
scope: crates/ferrobase-template/src/{render,registry,error}.rs
---

## Goal
At Html-kind load/first render, run the P3 engine rewrite; execute rewritten
text/actions; map errors to TemplateError::Escape; keep Text kind byte-identical;
remove the old runtime HtmlState only after strict corpus 0 gaps.

## Acceptance
- CONTEXT_VECTORS_STRICT=1: 0 fail.
- 84+ template tests + mail goldens + 537 oracle.
