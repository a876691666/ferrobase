---
id: W23-T2
title: Update path hydrates existing/current through Record
status: blocked
blocked_by: [W23-T1]
scope: crates/ferrobase-api/src/records.rs
---

## Goal
Use `Record` for the existing/current state in `update_record_internal`; keep
auth password/tokenKey merge and SQL params Map-based in this ticket.

## Acceptance
- Existing-row hooks/validation see equivalent values; update envelope unchanged.
- 537/537 + targeted update/rollback tests.
