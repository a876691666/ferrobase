---
id: W23-T6
title: Hash auth passwords before model/record hook payloads (PB Save semantics)
status: ready
blocked_by: [W23-T5]
scope: crates/ferrobase-api/src/records.rs
---

## Goal
PB `forms.RecordUpsert` hashes password fields at submit time, so `OnRecordUpdate`
/ `OnModelUpdate` and validation see the bcrypt hash, not plaintext. Ferrobase
currently exposes plaintext in before/validate hooks and hashes only at write.
Align hook payloads to PB while keeping form-level password errors readable.

## Acceptance
- create/update (HTTP + internal) record/model before+validate hooks see the
  persisted hash (and final tokenKey); execute/success unchanged.
- password form errors still report field names, not hash text; no wire change.
- targeted hook/auth tests + 537 by parent.
