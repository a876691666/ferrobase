# Schema fuzz — semantic (fresh-connection) comparison

**Corpus:** same deterministic generator as the strict schema campaign: seed
20261130, 6 rounds × 750 units, 3,510 collection definitions, 800 import
requests, records/views/auth in between.

## Result

| Metric | Value |
|---|---:|
| Comparisons | **19,947 / 19,947** |
| Semantic mismatches | **0** |
| Status / code / envelope mismatches | 0 |
| Schema-body mismatches | 0 |
| Transport errors | 0 |
| Collection creates 200/200 | 1,857 |
| Collection creates 400/400 | 710 |

The earlier strict run was **19,940 / 19,941**: one `BrokenPipeError` on a
reused keep-alive socket. A single-case retest then ran 1,000 `requests`
sequences plus 5,000 raw HTTP/1.1 keep-alive sequences with **0** errors. That
confirmed the lone hit was a connection-close race, not a schema result.

## Changes in the semantic campaign

These are test-harness changes only; no server code was changed.

1. **One TCP connection per request.** The fresh-connection mode closes the
   previous socket before every request. This removes the keep-alive close
   race from a *schema* comparison; it would not be appropriate for a dedicated
   keep-alive transport test.
2. **Normalize two known Go 1.27 JSON error nondeterminisms** in `message`
   strings only:
   - modal verb `json: cannot unmarshal` vs `json: unable to unmarshal`
     (Go randomizes this once per process);
   - for a field with both `min` and `max` supplied as numbers instead of
     strings, Go reports whichever invalid key its map iteration reaches first
     (`/min` or `/max`). Ferrobase deterministically reports `/min`.
   Every other field (status, code, envelope, other message text) is still
   compared exactly.

Evidence for the second item: replaying the single import request 50 times on
the same Go process produced `/min` 30 times and `/max` 20 times; Ferrobase
produced `/min` 50/50. Go's choice is random per request, so the message text
cannot be compared literally without normalizing that one field path.

## What is still compared strictly

- HTTP status codes
- Error codes and `data` structure
- Collection JSON, field definitions, rules, indexes and auth options
- Record create/update/list/view payloads
- Import success/failure status and all non-random message content
- Delete/truncate/get-missing behaviour
- Auth methods and invalid-login responses

Only the two documented Go-random message fragments are relaxed. The strict
byte/order score remains available as the older 19,940/19,941 result.

## Provenance

- Ferrobase `target/debug/ferrobase` at `9ee5e80` (no runtime schema changes)
- Go oracle: PocketBase v0.42.3 (`022d53e`)
- Command: `FRESH_CONN=1 python3 fuzz_fresh.py --rounds 6 --units 750 --out-dir /tmp/fb-schema-fuzz/fresh-semantic`
- Local artifacts: `/tmp/fb-schema-fuzz/fresh-semantic/` (`REPORT.md`,
  `summary.json`, empty `mismatches.jsonl`)
