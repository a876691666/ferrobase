---
id: W23-T4
title: HTTP create auth merge through the Record helper
status: ready
blocked_by: []
scope: crates/ferrobase-api/src/records.rs
---

## Goal
Make the HTTP create path (`create_record_with_rules` / its auth preparation)
use the same Record-aware auth merge/hash/rotation helper as W23-T3, without
changing validation order, error envelopes or the stored/response Map.

## Acceptance
- HTTP auth create (password, passwordConfirm, optional tokenKey) uses one
  hydration/merge path; SQL/response still Map.
- Targeted auth/create/password/superuser tests; 537 oracle by parent.
