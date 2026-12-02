---
id: TPL-B4
title: Complete Go attrTypeMap URL/JS/CSS attributes
status: blocked
blocked_by: [TPL-B2]
scope: crates/ferrobase-template/src/render.rs
---

## Goal
Close P0 gap class G21: URL attributes missing from the runtime allowlist
(`archive`, `icon`, `classid`, `codebase`, etc.) and any JS/CSS srcset types
Go's `attrTypeMap` marks specially. Use Go 1.26.4 `attr.go` as the table source.

## Acceptance
- G21 context-vector rows match; add rows for every Go URL attr.
- No regression in 84+ template tests; full gates.
