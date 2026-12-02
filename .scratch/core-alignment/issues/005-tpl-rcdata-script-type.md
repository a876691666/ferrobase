---
id: TPL-B2
title: RCDATA and script type contexts
status: blocked
blocked_by: [TPL-B1]
scope: crates/ferrobase-template/src/render.rs
---

## Goal
Treat `<title>/<textarea>` as RCDATA and `<script type="text/plain">` as
non-JS, matching Go; keep current JS escaping for JS script types.

## Acceptance
- Go vectors for title/textarea/script type; 82+ tests pass; 537/537.
