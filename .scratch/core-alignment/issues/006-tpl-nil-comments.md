---
id: TPL-B3
title: Nil prints empty and JS HTML-like comments
status: blocked
blocked_by: [TPL-B2]
scope: crates/ferrobase-template/src/render.rs
---

## Goal
Match Go for nil/missing actions in Html mode (empty string, not `<no value>`)
and neutralize JS `<!--`/`-->` comments.

## Acceptance
- Go vectors; tests for nil and JS comments; full gates.
