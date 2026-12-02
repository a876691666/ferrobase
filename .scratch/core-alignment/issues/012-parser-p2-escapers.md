---
id: PARSER-P2
title: Port html/js/css/url/attr escapers
status: blocked
blocked_by: [PARSER-P0]
scope: crates/ferrobase-template/src/{html_escape,js,css,url,attr}.rs
---

## Goal
Port escapers and attribute tables from Go 1.26.4, with per-table unit vectors.
No Renderer integration.

## Acceptance
- Escaper corpus green; existing 82 tests unchanged.
