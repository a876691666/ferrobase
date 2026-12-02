---
id: W23-T5
title: HTTP update auth merge through the Record helper
status: ready
blocked_by: [W23-T4]
scope: crates/ferrobase-api/src/records.rs
---

## Goal
Make `update_record_with_rules` use `merge_auth_record` for the existing auth
row + submitted patch, removing the duplicated Map restore/prepare/refresh at
the HTTP update call site while keeping SQL/response Map and all hook order.

## Acceptance
- HTTP update password/email/tokenKey matrix unchanged; form errors before
  record errors; hidden columns still hidden; targeted tests + 537 by parent.
