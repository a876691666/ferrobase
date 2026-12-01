# ADR 0005 — No JavaScript migrations, no migration runner

## Status

Accepted (2026-12-01). Product decision: explicitly not doing.

## Context

PocketBase projects usually keep their schema in `pb_migrations/*.js` (sometimes
`.ts`), executed by the embedded goja runtime. Ferrobase has no JavaScript
runtime (ADR 0002), so those files cannot run. A copied `pb_data` is therefore
not always enough for an existing deployment: the schema may live only in the
JavaScript migration history.

Three paths were on the table (the former P0.4 in [todo.md](../todo.md), now
listed under P2):

- **A — new projects only:** ship nothing, document the boundary.
- **B — one-time runner:** bundle PocketBase, replay the JS history, export the
  resulting schema.
- **C — port/assist:** generate a Rust/DDL skeleton from the applied history
  for manual review.

## Decision

Take **option A**. Ferrobase ships no JavaScript migration execution and no
migration tool, and none is planned:

- `.js`/`.ts` files in the selected migrations directory make every
  schema-applying command fail with exit code 1 and name the offending files,
  instead of booting with a schema that was never applied;
- there is no JS→Rust converter, no embedded PocketBase runner and no
  `history-sync`-style import;
- adapting a JS-migration project is the operator's one-time step: run
  PocketBase for that migration, then keep the schema as compiled Rust
  migrations (`ferrobase migrate create`).

The CLI behavior is already implemented and tested; this ADR records that the
remaining work is a documentation and product-scope statement, not a backlog
item.

## Consequences

- Failure mode is loud and unambiguous: a JS-migration project cannot start
  half-migrated by accident.
- Existing PocketBase users must do a one-time manual port before switching
  binaries. README, `production.md`, the Rust-migrations docs page and the
  static site say so in the same words.
- A convenience runner would be a *new* product decision that reopens this ADR,
  not a gap in v1 scope.