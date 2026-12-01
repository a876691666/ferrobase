# Contract baselines

These files freeze the inputs of the wire-contract tests so a refactor cannot
silently change what "compatible" means.

| File | Purpose | Regenerate |
|---|---|---|
| `compat-537.json` | SHA-256 of every file under `tests/compat/cases/**` and `tests/compat/golden/**`, plus the 537-case count. | `node tools/contract/verify-baseline.mjs --write` |
| `routes.txt` | Snapshot of the HTTP route inventory (`docs/generated/routes.md`, 58 registrations). | Extract from `docs/generated/routes.md` when that inventory changes. |
| `hooks.txt` | Snapshot of the Go `On*` hook inventory (`docs/generated/hooks.md`, 88 hooks). | Extract from `docs/generated/hooks.md` when that inventory changes. |

## Compat guard

```bash
node tools/contract/verify-baseline.mjs --check
# or
npm run contract:baseline
```

The check fails on added/removed/changed case or golden files and prints the
relative paths plus short hash transitions. `COMPAT_BASELINE_ACCEPT=1` is the
explicit escape hatch for a reviewed byte change (for example recapturing a
golden); it rewrites `compat-537.json`. The 537-case count is a hard invariant:
adding or removing a case is a contract change and must update this guard's
constant and the baseline deliberately, never through the accept variable.

The guard only reads `tests/compat`; it never modifies it.

## Route/hook snapshots

`docs/generated/routes.md` and `docs/generated/hooks.md` are the current
inventories, so these are real snapshots rather than placeholders. They are
kept as plain `METHOD PATH` / hook-name lines so a future route-coverage test
can compare them without a Markdown parser. If the generated inventories move
or disappear, replace these with the same provenance header and a TODO note.