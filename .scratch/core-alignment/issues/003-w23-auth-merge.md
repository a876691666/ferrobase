---
id: W23-T3
title: Move auth password/tokenKey merge to Record-aware helper
status: blocked
blocked_by: [W23-T2]
scope: crates/ferrobase-api/src/records.rs
---

## Goal
Extract the create/update auth password/tokenKey merge into one Record-aware
helper without changing hashing, rotation or error text.

## Acceptance
- Auth create/update/login matrix unchanged; 537/537.
- New focused tests for password change + tokenKey rotation.
