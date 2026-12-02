---
id: W23-T1
title: Create path uses Record for validation/hook payload, keeps Map storage
status: ready
blocked_by: []
scope: crates/ferrobase-api/src/records.rs
---

## Goal
In `create_record_internal`, hydrate the validated input into a `Record` before
the record hooks/validation phase, use it for hook/new-record payload access,
and keep the existing Map-based SQL/files/response boundary. Do not migrate
auth password/tokenKey merge in this ticket.

## Acceptance
- No wire/hook-order change: 537/537 oracle, targeted create/auth tests.
- `Record` is constructed once; no duplicate hydration.
- New test: create hook sees a Record with the submitted values.
- `cargo test -p ferrobase-api` + clippy/fmt green.
