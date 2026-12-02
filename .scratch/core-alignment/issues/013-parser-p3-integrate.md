---
id: PARSER-P3
title: Integrate escape pass into Renderer, delete runtime MIME tracker
status: blocked
blocked_by: [PARSER-P1, PARSER-P2, PARSER-P0]
scope: crates/ferrobase-template/src/{render,registry,error}.rs
---

## Goal
Wire P1 context/transition + P2 escapers into a one-time load-time escape pass
for TemplateKind::Html; rewrite text/actions; add TemplateError::Escape; remove
the old runtime HtmlState only after all P0 vectors pass (strict mode 0 gaps).
Text-kind mail bytes must remain identical.

## Acceptance
- CONTEXT_VECTORS_STRICT=1: 0 fail.
- Existing 84 template tests + mail layout goldens.
- Full workspace + 537 oracle; docs/RFC 0005 updated.
