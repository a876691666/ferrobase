# Parallel playbook

AGENTS.md §2/§3 carry the rules; this file carries the templates, the commands
and the failure modes that motivated them. Read it before fanning out, and
update it when a wave fails in a new way.

## 1. The decision, in one table

Every task records one line on its board before the first `subagent` call:
`- Wave: serial — <why>` or `- Wave: wave/<n> (<owners>)`. A serial wave of
three or more tickets must say why it cannot be a wave, and `verify` rejects
the line without it. Then:

| Situation | Decision | Why |
|---|---|---|
| 1 ticket, 1 file, or a shared signature | `serial` | the parent is faster than a brief + report round trip |
| 2+ tickets, pairwise-disjoint files, each ≥5 tool calls | `wave/<n>`, **mandatory** | the work is independent; serialising it wastes the only parallelism available |
| more than 5 disjoint tickets | waves of ≤5 | §3 cap; more lanes than that cannot be reviewed in one gate |
| wide refactor (rename, shared type) | expand → migrate → contract, single-threaded | every lane would edit the same call sites |

The failure this prevents is not "too many agents". It is the task that *could*
have been a wave being done serially by the parent, for hours, with no second
brain (see §5).

## 2. Artifacts

```
.scratch/<slug>/
  baseline.json        wave.mjs snapshot   (dirty tree at task start)
  wave-plan.json       parent, single-threaded, before dispatch
  progress.md          board: `- Fan-out:` triage line + one row per ticket
  issues/NN-*.md       plan: the ticket files
  agents/<owner>.md    one report per lane, quoted command output
```

`wave-plan.json`:

```json
{
  "wave": 1,
  "lanes": [
    {
      "id": "01",
      "owner": "lane-filter",
      "objective": "Filter lexer/parser + SQL renderer; no resolver changes",
      "boundary": ["crates/ferrobase-filter/src/**"],
      "command": "cargo test -p ferrobase-filter",
      "forbidden": ["Cargo.toml"],
      "report": ".scratch/filter-wave/agents/lane-filter.md"
    }
  ],
  "parent": ["AGENTS.md", "package.json", "tools/agents/**"],
  "external": ["crates/other/src/lib.rs"]
}
```

`external` is for a **second session** working in the same checkout: exact
paths only, and `audit` reports them with a warning. It is an attribution, not
a waiver — leave it empty for this repo's normal one-session work.

Rules the checker enforces (`node tools/agents/wave.mjs plan <slug>`):

- 2–5 lanes; unique `owner` and `id`; `objective`, `command`, `report` present.
- `boundary` entries are repo-relative prefix globs; two lanes may not overlap
  (`crates/a/**` and `crates/a/src/x.rs` collide by construction).
- `report` is `.scratch/<slug>/agents/<owner>.md` — the file name is the owner.
- `command` may not be an integration-gate command (`--workspace`,
  `fmt --all`, `compat:oracle`).
- `parent` must not overlap a lane: one writer per path.
- The root `Cargo.toml`/`Cargo.lock` and the board are never lane paths.

## 3. Commands

| When | Command | What it proves |
|---|---|---|
| task start | `npm run agents:fanout -- <slug>` | items, ready count, largest disjoint group; reads `issues/*.md` first and falls back to board rows — writes the `- Fan-out:` line |
| task start | `npm run agents:snapshot -- <slug>` | the tree as found; without it `audit` is blind. A second run is refused — `--force` resets attribution, so it is a deliberate loss |
| before dispatch | `npm run agents:plan -- <slug>` | the contract is complete and disjoint |
| before dispatch | `npm run agents:brief -- <slug> <owner>` | the prompt you paste, rendered from the checked plan |
| after landing | `npm run agents:check -- <slug>` | every row has owner + boundary, every report exists, quotes its command, and no forbidden command was run |
| after landing | `npm run agents:audit -- <slug>` | every write since the snapshot belongs to exactly one lane or to `parent` (a `serial` task skips: it has one writer) |

Exit codes are the contract: `0` pass, `1` violation, `2` usage error. The two
land-time commands are gate items in AGENTS.md §4.

Script ↔ subcommand, since the names are close: `agents:plan` runs
`wave.mjs plan` (before dispatch), `agents:check` runs `wave.mjs verify`
(after landing), `agents:audit` runs `wave.mjs audit`, `agents:snapshot` runs
`wave.mjs snapshot`, `agents:brief` runs `wave.mjs brief`. Error text always
names the subcommand.

## 4. Worked example

`complexity-migration` was a real wave: seven tickets, five of them disjoint
code files, run as five lanes plus the parent's two integration tickets.

```json
{
  "wave": 1,
  "lanes": [
    { "id": "03", "owner": "t03", "objective": "Scalar SQL facade in js-027 + spec_life_008",
      "boundary": ["examples/pb-corpus/src/scenarios/jsvm_boundary/js-027.rs",
                   "examples/pb-corpus/src/scenarios/lifecycle_transaction/spec_life_008.rs"],
      "command": "cargo test -p pb-corpus --test jsvm_boundary", "report": ".scratch/pb-corpus/agents/t03.md" },
    { "id": "04", "owner": "t04", "objective": "File-download hook shape",
      "boundary": ["examples/pb-corpus/src/scenarios/files_batch/spec_files_001.rs"],
      "command": "cargo test -p pb-corpus --test files_batch", "report": ".scratch/pb-corpus/agents/t04.md" }
  ],
  "parent": [".scratch/pb-corpus/agents/*.md", "examples/pb-corpus/src/scenarios/record_hooks/rec-014.rs"]
}
```

What to copy from it: one file set per lane, one test binary per lane, and the
parent keeping only the cross-file ticket.

## 5. Failure modes observed in this repo

| Failure | What it looked like | Detection now |
|---|---|---|
| **Serial by default** | `hook-dx5`: six tickets, all `Blocked by: None`, disjoint files (`async_hooks.rs`, `events.rs`, testkit, `fixture.rs`, `app.rs`), yet 6/6 done by the parent in 78 minutes; no `agents/` directory. | §2.1 makes the wave mandatory; `plan` refuses a 1-lane plan; `verify` **recomputes readiness and disjointness from the tickets** and fails any `serial` board with two or more ready, disjoint tickets — a written reason does not override it. |
| **Triage never asked** | No board records an item count; `hook-dx5` never asked whether the six tickets could run together. | `agents:fanout` prints items / ready / largest disjoint group; `verify` rejects a board without the `- Fan-out:` line and a `serial` decision when `items>=2, disjoint=yes`. |
| **A lane running the gate** | `hook-dx` `w07` ran `cargo fmt -p` and reformatted another lane's `batch.rs`; lanes in `hook-dx3/4` report their own "verified". | §3: a lane works only; the gate is the parent's, once, after every lane reports. `verify` fails reports that paste gate commands. |
| **Fan-out with no contract** | `hook-scaffold`: three subagents dispatched, 25 minutes of zero output, all aborted; parent redid the work. | `brief` + `check` before dispatch; `verify` fails on an empty report or a report that does not quote its command. |
| **Board that omits tickets** | `pb-corpus`: 17 tickets, 0 rows; `core-alignment`: 16 tickets, no `progress.md`. | `verify` fails when `issues/NN-*.md` has no matching row. |
| **Stale rows on a verified board** | `hook-dx3`/`hook-dx4`: `in-progress/—` and `running/—` rows left on boards with verdict `verified`. | `verify` fails when a verified board has open rows or unchecked gate items. |
| **Boundary escaped, noted as harmless** | `complexity-migration` review: `mod.rs` changed outside the boundary, written up as "零影响". | `audit` attributes every write; `verify` rejects a report missing its command; the lane is void, not patched. |
| **Owner and report drift** | `hook-dx2` owner `W1a` vs report `w01.md`; `hook-dx` 17 owners, 15 reports. | the report file name must equal the owner. |
| **A second session in the same tree** | During this very task another session edited `crates/ferrobase-api/src/hook_registry.rs` and `crates/ferrobase-hook-derive/src/lib.rs`; `audit` flagged both as unattributed. | declare its exact paths under `external`; `audit` still warns, so the write stays visible instead of becoming noise. |

## 6. Limits — state them, do not paper over them

- **`audit` cannot prove order.** It sees the diff since `baseline.json`; if you
  snapshot *after* the first edit, those edits are invisible. The snapshot is
  step 0, not a cleanup step.
- **`.scratch/` is gitignored**, so `audit` skips it by design. Board and
  reports are checked by `verify` instead. A `serial` task has no plan to
  attribute against, so `audit` reports SKIP and passes.
- **CI cannot run the wave checks.** `.scratch/` is not in the repo; the CI job
  runs `npm run agents:test` (the checker's own tests) only. The gate is local.
- **One plan and one baseline per task.** A second wave re-snapshots after
  wave 1's audit is recorded in the log; `snapshot` refuses to overwrite unless
  `--force`, so the reset is deliberate and visible.
- **`verify` reads the tickets.** Only `**Blocked by:**` and
  `**File boundary:**`, and only glob tokens: a token with a space is prose and
  is ignored, and a warning says the readiness check is off for that ticket.
- **A green `verify` is not a green build.** The integration gate (fmt, clippy,
  workspace tests, oracle, both review axes) still runs once, on the merged
  tree, after every wave lands.