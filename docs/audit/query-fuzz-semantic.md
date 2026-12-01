# Query fuzz — semantic (order-insensitive) comparison

**Corpus:** 10,900 deterministic queries (10,100 valid + 800 malformed, seed
424242) against Ferrobase and PocketBase v0.42.3.

## Result

| Metric | Value |
|---|---:|
| Strict byte/order matches | 10,894 / 10,900 (99.94 %) |
| **Semantic matches** | **10,900 / 10,900** |
| Status mismatches | 0 |
| Pagination metadata mismatches | 0 |
| Membership (missing/duplicate id) mismatches | 0 |
| Item-value mismatches | 0 |
| Transport mismatches | 0 |

The six strict misses are deliberately compared order-insensitively:

| Class | Count | Why order is not comparable |
|---|---:|---|
| Multi-relation sort/filter | 5 | A base record relates to several rows; the `ORDER BY` value comes from a representative row. Go picks the first joined row via a plan-dependent `DISTINCT` query; Ferrobase picks the deterministic minimum. Both are valid business orders. |
| `@random` | 1 | Two independent random draws cannot be required to agree; compare metadata and page cardinality instead. |

## Deterministic pagination for joined sorts

A multi-valued or back-relation sort key is evaluated on a `SELECT DISTINCT
base.* … ORDER BY joined.column` query. The key comes from *one* joined row, and
which row survives `DISTINCT` is SQLite's plan choice. That makes the key
plan-dependent in Go itself: adding an index on the joined table plus
`ANALYZE` changed Go's own order for **all five** residual queries (for example,
case 5's modified-plan order first diverges from the unmodified Go order at
index 18, the same index where the live Go/Ferrobase page diff sits).

Ferrobase therefore guarantees the property pagination needs instead of copying
the plan artifact: when a client sort contains a multiple/back-relation key and
does not already name `id`, `@rowid` or `@random`, the base `id ASC` is appended
as the final `ORDER BY` key. Client keys and their `ASC`/`DESC` directions are
untouched, and single-valued relation/plain/JSON sorts keep Go's exact
`ORDER BY` (they produce one joined row per base record, so no representative
row is involved). An explicit `id` is never duplicated.

Result: every page walk returns each base record exactly once, and the full
sequence is identical for every page size and every insertion/rowid order —
the data restored from a backup or imported in a different order paginates the
same way. `sort=<field>,id` stays a valid explicit recipe; it is now also the
default behavior for joined sorts.

## Comparator policy — business order, not Go byte order

1. **Ordinary sorts stay strict.** A single field or a multi-field sort without
   an ambiguous relation key must have the same id sequence.
2. **Multi-relation sorts are order-insensitive.** The comparator fetches every
   page with `perPage=100`, keys items by id, and compares:
   - `totalItems` and total id count
   - complete id set (no missing/duplicate records)
   - every canonicalized item body (so a value difference still fails)
   It does **not** require page membership or page order to match Go.
   Ferrobase's own order is still deterministic and page-stable (the base `id`
   tiebreaker above); the relaxation only covers Go's plan-dependent
   representative row.
3. **`@random` is metadata-only.** Status, `page`/`perPage`/`totalItems` and
   page cardinality must match; random ids are not compared.
4. **Everything else is strict.** Status codes, envelopes, pagination fields,
   fields/expand payloads, filter results and malformed requests retain exact
   comparison.

This is intentionally *not* “sort both arrays by id and call it equal”. The
relaxation applies only where the upstream query itself has no single
deterministic business order; ordinary sorted queries still have to be sorted.

## Provenance

- Ferrobase `target/debug/ferrobase` (master at the time of the run)
- Go oracle: PocketBase `022d53e` (`v0.42.3+1` refactor; same results as the
  pristine `v0.42.3` tag in the prior run)
- Fixture: 2,000 `fz_posts`, 300 `fz_comments`, 25 tags, 20 authors, 6 auth
  members; explicit ids and identical field definitions on both sides
- Local artifacts: `/tmp/fbfuzz3/semantic-run2/` (`results.json`, run log)
- The older exact-order report is `/tmp/fbfuzz3/final-run/report.md`; its five
  order-only queries and one `@random` are the same six analysed here.

## Why not force exact Go order

Go's order for these five queries depends on SQLite's `DISTINCT` representative
row and on plan state (indexes and `sqlite_stat1`). Reproducing it exactly would copy an
implementation-plan artifact into Ferrobase and make its order unstable. The
semantic policy keeps a deterministic business order and verifies the data that
matters: same records, same values, same totals.

The plan dependence was re-proved on 2026-12-01 against the same Go oracle used
for the corpus: on a copy of the oracle data directory, adding
`fz_comments(post)`/`fz_comments(score)` indexes and running `ANALYZE` changed
Go's own order for all five residual queries while status, `totalItems`, id set
and item bodies stayed identical. No single Ferrobase order can match Go for
every page size and plan state, so exact parity is not a reachable contract
here.
