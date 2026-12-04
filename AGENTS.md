# Ferrobase — agent instructions

Project vocabulary and the meaning of "the observable contract" live in
[CONTEXT.md](CONTEXT.md); specs live in `docs/specs/`. Read those before
proposing design changes.

## 1. Development work starts with a question, not an edit

Every conversation begins by classifying the request. Do that classification
**before** the first edit, the first `subagent`, and the first ticket:

- **Development** — implement a feature, fix a bug, refactor, change observable
  behaviour, add or repair tests, or move a contract/parity claim.
- **Not development** — a question, an explanation, a read-only investigation
  (`grep`/`codegraph`/`read` only), reviewing a diff someone else produced, a
  status report, or an ops/deploy task.

When the request is development, the **first action is an interactive
question**, not code. Ask with `ask_user_question`, with these choices:

> 这个需求要按开发流程走吗？
> - **走 ask-matt 流程（推荐）** — 澄清 → spec → tickets → 实现 → 评审
> - **直接开发** — 跳过拆分，按你的话直接改
> - **先只讨论** — 不动代码，先把方案聊清楚

Rules for the gate:

- **Ask once per task, not once per message.** A follow-up inside a task whose
  gate was already answered is not a new gate.
- **Wait for the answer.** No edits, no `subagent` fan-out, no ticket files
  until the user picks — reading nothing is better than reading the wrong plan.
- **Record the choice** in `progress.md` as `Flow: ask-matt | direct | discuss`.
- **走 ask-matt** → follow §1.1 verbatim.
- **直接开发** → the user's instruction replaces the *planning* stages; §2
  (split), §3 (ownership/parallelism), §4 (progress) and §5 (verification gate)
  still apply. Skipping the flow never means skipping verification.
- **先只讨论** → no code until the user says go; conclusions go into the
  conversation or a spec file, not into edits.
- If the user already said "don't run the flow" earlier in the session, do not
  ask again.

### 1.1 The flow the gate leads to

The flow is [.dsh/skills/ask-matt/SKILL.md](.dsh/skills/ask-matt/SKILL.md):
**idea → spec → tickets → implement → review**.

The flow skills are `disable-model-invocation: true`, so they are not in your
tool catalog and the human starts them with `/ask-matt`. That does not make
them optional: **`read` the flow file and follow it verbatim.** Never
re-derive the process from memory or paraphrase it.

| Stage | Skill file | Note |
|---|---|---|
| route the request | `.dsh/skills/ask-matt/SKILL.md` | human runs `/ask-matt` |
| sharpen the idea | `.dsh/skills/grill-with-docs/SKILL.md` (has a codebase) or `grill-me` (no codebase) | one unbroken context window through ticketing |
| plan, then split | `.dsh/skills/to-spec/` → `.dsh/skills/to-tickets/` | writes `.scratch/<feature>/issues/NN-*.md` |
| build one ticket | `.dsh/skills/implement/SKILL.md` → drives `.dsh/skills/tdd/` | one ticket per fresh context |
| review the diff | `.dsh/skills/code-review/SKILL.md` | model-invocable; two axes in parallel sub-agents |
| a hard bug | `.dsh/skills/diagnosing-bugs/SKILL.md` | model-invocable; loop before theorising |

The tracker is configured: see
[docs/agents/issue-tracker.md](docs/agents/issue-tracker.md) — local files
under `.scratch/<feature-slug>/issues/<NN>-<slug>.md`, no external service, so
the `/setup-matt-pocock-skills` step is skipped.

Absent skills the copied files still reference — do not invoke them:
`grilling`, `handoff`, `wayfinder`, `improve-codebase-architecture`,
`hitl-loop`, `research`, `teach`, `writing-great-skills`. When a stage depends
on one, **keep the stage and substitute its shape, then say so** in
`progress.md` — e.g. `grill-with-docs`/`grill-me` are thin wrappers over
`/grilling`, so run the interview directly in this conversation and still write
the glossary/ADR it would have written. Never silently skip a stage.

Context between tickets: clearing it is allowed *only because* the spec, the
tickets and the progress file are already on disk. If they are not, do not
clear — finish the artifacts first.

### 1.2 Goals carry the contract

A DSH goal outlives the turn that creates it: it is re-read on every
continuation round. So "follow AGENTS.md" cannot live in the agent's memory —
it has to be in the objective text. Every `create_goal`, and every
`update_goal` (`edit`) that changes the objective, takes its text from:

```bash
npm run agents:goal -- <slug> "<the request, one sentence>"
```

and the result must pass:

```bash
npm run agents:goal:check -- <slug> "<objective>"
```

A compliant objective contains `必须强制遵守 AGENTS.md` with the §1 gate,
§2.1 fan-out, §3 lane-boundary, §4 progress-line and §5 gate sections named,
plus `.scratch/<slug>/progress.md`. Hand-editing an objective re-opens the
drift; re-template instead. A goal without the clause is a process violation,
not a style nit: the continuation round that forgets §2.1 is the one that
serialises a parallel task.

## 2. Split until slices cannot collide

Split by **blast radius**, not by layer. The unit is a **lane**: one crate or
directory, one owner, exactly as [docs/parallel-plan.md](docs/parallel-plan.md)
lays out for the eight subsystem lanes. A slice is ready when all four hold:

1. It is a **vertical** tracer bullet — schema → core → API → tests — not a
   horizontal slice of one layer.
2. It touches a **disjoint file set** from every other slice running at the
   same time.
3. It has one **command that proves it** (`cargo test -p <crate> --test <name>`,
   a specific oracle case), runnable alone.
4. It fits in one fresh context window.

If two slices must edit the same file, they are **one ticket** or they are
**serial**. A cross-cutting rename or a shared-signature change is a **wide
refactor**: sequence it expand → migrate in batches → contract, and run it
single-threaded, never as a parallel slice.

Scale effort to the task (matches the sources in §6): a one-file tweak = 1
agent, 3–10 tool calls; a comparison across two subsystems = 2–4 agents; a
full hook/parity wave = 3–5 agents per wave, several waves. Fanning out a
5-minute edit into 6 agents is a defect, not diligence.

### 2.0 The homogeneous-repeat stop rule

**The moment you are doing the third "same edit, different file", stop.** That
is not one ticket; it is the raw material of several lanes.

The signal is mechanical, so there is no judgement to get wrong:

| You notice | It means |
|---|---|
| ≥3 files needing the same rewrite | A batch, not a ticket — split by directory and re-triage |
| The same import/signature change in a second file | A shared prerequisite (§3), not per-file work |
| Typing the same comment or doc line again | The work is a template; write the template once |
| Each new file takes longer than the last | Context is filling with repetition; a fresh lane is cheaper |

Hand-writing the fourth homogeneous edit already costs more than writing one
`wave-plan.json`. A "migrate 124 files" instruction is **never** one ticket:
it is one ticket per directory that owns those files.

This rule exists because the failure is silent — a parent that hand-migrates
121 files looks busy and is 20× slower than 3 lanes doing it, with no rule
violated until someone counts.

### 2.1 Fan-out is a decision, not a mood

**Every** task starts with a triage, not only the ones that look big:

```
node tools/agents/wave.mjs fanout <slug>   # or npm run agents:fanout -- <slug>
```

It prints the item count, how many are ready (`Blocked by: None`), and the
largest pairwise-disjoint group; it reads `issues/*.md` first and falls back
to the board rows when a task has no ticket files. Record the answer on the
board **before the first `subagent` call**, in this exact shape:

```
- Fan-out: items=<n>, disjoint=<yes|no|unknown>, decision=<wave/<n>|serial>
```

plus `- Wave: serial — <why>` or `- Wave: wave/<n> (<owners>)`. A missing
`Fan-out` line is an error; a `decision=serial` with `items>=2, disjoint=yes`
is an error; a serial wave with three or more items also needs the one-line
reason. `verify` recomputes the numbers from `issues/NN-*.md`, so a
self-declared `disjoint=no` cannot hide two ready, disjoint tickets.

| Situation | Decision |
|---|---|
| 1 item, or items sharing a file/signature | `serial`; the parent does it. |
| **≥2 items, pairwise-disjoint, independent** | `wave/<n>`; **must** fan out — this is the user's requirement, not a preference. |
| More than 5 disjoint items | Waves of ≤5, each with its own plan. |
| An item needs a shared signature change | Not a lane: expand → migrate → contract, single-threaded. |

Size only sets the lane count (a wave of two one-line edits is still a wave);
it never turns "can parallelize" into "may serialize".

Before dispatch the parent writes, single-threaded:

0. `node tools/agents/wave.mjs snapshot <slug>` — record the tree as found, so
   `audit` can tell this task's writes from the previous wave's.
1. `.scratch/<slug>/wave-plan.json` — one lane per ticket: `id`, `owner`,
   `objective`, `boundary`, `command`, `report`, plus `parent` for the paths
   the parent itself will write
   ([shape and example](docs/agents/parallel-playbook.md)).
2. The `progress.md` rows, each with owner + file boundary.
3. Each lane's brief: `node tools/agents/wave.mjs brief <slug> <owner>`.

A wave is 2–5 lanes (3–5 is the working range; two disjoint ready tickets are
enough).
`node tools/agents/wave.mjs plan <slug>` (`npm run agents:plan`) must exit 0
**before** dispatch. It enforces the lane count, unique owners,
pairwise-disjoint boundaries, a complete objective/command/report per lane, and
rejects integration-gate commands (`--workspace`, `fmt --all`,
`compat:oracle`) as lane commands. A hand-written prompt is a bypassed check.

The decision is not just recorded, it is **recomputed**: `verify` reads every
`issues/NN-*.md`, and if two or more tickets say `Blocked by: None` and their
`File boundary` globs are pairwise disjoint, a `- Wave: serial` is an error. A
reason sentence does not override a structural fact — merge the tickets or
write the real blocker edge.

**Re-triage the moment the scope changes** — do not wait for the task to end:

| Trigger | Why the old answer is stale |
|---|---|
| The user widens the request ("also do X", "all 124 of them") | One ticket became a batch (§2.0) |
| A ticket's real file count exceeds its brief by ~3× | Its boundary was drawn for a smaller job |
| You are on the third homogeneous file | §2.0 stop rule fired |
| A lane reports a blocked edge that no longer exists | The graph changed under the plan |

Re-run `agents:fanout`, rewrite the `Fan-out` line, and — if the decision
flips — say why in the `Wave` line (`- Wave: wave/2 (a,b,c) — ticket 15
became 11 disjoint family directories`). `verify` rejects a `Fan-out` line
whose counts no longer match `issues/`.

The judgement is about **structure, not size**: 100 files in one directory is
still one lane (their boundaries are not disjoint); 11 directories of 10 files
each is the raw material for 11 lanes.

## 3. Parallelism: one checkout, shared working tree, no worktrees

All agents work in **this checkout at the same cwd**, in the same working
tree. This is deliberate — and it is only safe with the ownership rules below.
Lane ownership (who writes which paths) is
[docs/parallel-plan.md](docs/parallel-plan.md); its per-lane hard rules win on
specifics, the invariants here are the summary.

- **Forbidden in a dev subagent:** `git worktree`, `git checkout -b`,
  `git stash`, `git commit`, `git reset`, `cargo fmt --all`, `cargo fix`,
  editing the root `Cargo.toml`/`Cargo.lock` (a lane may add dependencies to
  its own crate's manifest), editing `.scratch/<slug>/progress.md`, or editing
  any file outside its assigned boundary.
- **Only development inside a parallel group.** No review, no verification, no
  "while I'm here" refactors, no doc sweeps: those would write across
  boundaries.
- **Always absolute paths**; never `cd` out of the checkout.
- **A second session may share this checkout.** Declare its working set in
  `wave-plan.json`'s `external` list (prefix globs plus `externalNote`); `audit`
  attributes those writes and warns, and you never touch them. Never widen
  `external` to make a red audit green.
- **Format/test scope:** inside the group, `cargo fmt -p <crate>` and
  `cargo test -p <crate>` / one test file only. Full `cargo fmt --all`,
  `cargo test --workspace`, `clippy --workspace` and the oracle belong to the
  integration gate — concurrent runs rewrite other lanes' files and contend on
  `target/`, hiding each other's breakage.
- **Cap:** 2–5 concurrent dev subagents per wave, 3–5 typical (`subagent`
  calls in one message, or one `workflow` phase). More than 5 → another wave
  with its own ownership table.
- **Before fan-out, the parent writes the contract single-threaded**: the
  ticket files, the trait/type signatures both sides must agree on, and the
  acceptance commands. Decisions made only inside one subagent's head are the
  documented cause of divergent parallel work (§6).
- **Shared prerequisites are not lanes — the parent does them first.** If two
  or more lanes would each need the same change (a re-export in every
  `mod.rs`, a new dependency in a crate they all touch, a signature they all
  call), that change is one step, done and verified before dispatch.

  The tell is mechanical: **two lane briefs contain the same sentence "first
  add X"**. When that happens, stop dispatching and do X once. Otherwise every
  lane re-derives it, they collide on the shared file, and the wave turns into
  a merge fight over an import line.

  Write what you did in the board's log so lanes can see it is already done:
  `- Pre-req: added \`boot_with_app\` re-export to 12 \`mod.rs\` — verified with cargo check -p pb-corpus`.
- **The brief is the contract.** A lane's prompt comes from
  `node tools/agents/wave.mjs brief <slug> <owner>` — the same fields `plan`
  validated. Editing the prompt by hand re-opens the drift the check prevents.
- **Out of boundary is out of contract.** If a report shows a write outside the
  lane's boundary, the lane is void: revert its files, re-scope, re-dispatch.
  Do not patch it in place — the patch is how two lanes fight over one file.
- **A subagent only works; it never verifies.** No `agents:fanout/plan/check/
  audit/test`, no `wave.mjs`, no `code-review`, no `cargo test --workspace`,
  `clippy --workspace`, `fmt --all` or `compat:oracle` — those are the parent's
  gate, run once after every lane has reported (§5). A lane that runs the gate
  is out of contract even if the command passes.
- **A report is the only evidence.** A subagent with no
  `.scratch/<slug>/agents/<owner>.md` did not work; a report without the raw
  output of its acceptance command did not pass.
- **STOP conditions** — halt the wave, fall back to `serial`, rewrite the
  contract the moment: two lanes write one file, a lane needs a shared
  signature, or a lane's command starts passing for a reason other than the one
  it was briefed for. "I'll just fix it here" is how divergent parallel work
  starts (§6).

### 3.1 A quiet lane is a dispatch problem, not a broken tool

**A subagent that stops without a report is the parent's job to restart.** The
parent is the dispatcher; a stalled lane is a stall in the dispatcher's loop,
not evidence that fan-out does not work here.

The wrong reaction — and it is the tempting one — is to conclude "subagents do
not work in this environment" and hand-do the task serially. That conclusion is
usually false and it is expensive: it converts a 3-lane wave into a
20× longer single-threaded slog, and the parent then reports the tool as broken
instead of its own dispatch.

The right loop, run on **every** lane that has not reported:

| Observation | Action |
|---|---|
| `list_agents` shows `inactive`, no report file | `send_message` to it: what it was doing, what is missing, ask it to continue |
| `running` but no file written for a while | `send_message` with a concrete next step, or let it finish |
| It reports "I was interrupted / my turn ended" | **Continue it** — resend the remaining brief; do not restart the ticket |
| It finished but wrote no report | `send_message` asking for the report file only |
| Cancelled or truly dead (tool error, not a stall) | Only then re-dispatch or interrupt-and-redo |

Concretely:

```
send_message(agent_id, "You stopped before writing anything. Continue ticket
NN: <the objective>. Your boundary is <paths>. Run <command> and write
.scratch/<slug>/agents/<owner>.md. Reply with the report path and one progress
line.")
```

Rules:

- **Re-send the brief, do not re-derive it.** A continued lane keeps its
  context; a restarted one loses every file it already read.
- **Diagnose before declaring anything broken.** Check `list_agents`, check the
  report directory, check whether it wrote any file. "No output" after a stall
  is a stalled turn, not a broken facility.
- **Only after a lane has been continued twice with no progress** may the
  parent take that ticket over itself, and the board must say so:
  `- Lane <owner>: continued 2×, no output — parent took over at <HH:MM>`.
- **Never downgrade the whole task to serial because one lane stalled.** Other
  lanes keep going.
- **A stall is not a §3 STOP condition.** STOP means "two lanes fight over one
  file"; a quiet lane means "send it another message".

## 4. Progress: one file per task, one line per tool call

**At task start, before reading code**, create
`.scratch/<feature-slug>/progress.md` from this shape:

```markdown
# <task> — progress
- Goal: <one sentence, the user's words where possible>
- Baseline: <commit sha>   Branch: <branch>
- Tickets: .scratch/<slug>/issues/
- Fan-out: items=<n>, disjoint=<yes|no|unknown>, decision=<wave/<n>|serial>
- Wave: serial — <why> | wave/<n> (<owners>)
- Started: <HH:MM>

| # | Ticket | Owner | File boundary | Status | Evidence |
|---|--------|-------|---------------|--------|----------|
| 01 | … | parent | crates/a/src/x.rs | todo | — |

## Verification gate
- [ ] npm run agents:audit -- <slug>
- [ ] npm run agents:check -- <slug>
- [ ] cargo fmt --all -- --check
- [ ] cargo clippy --workspace --all-targets -- -D warnings
- [ ] cargo test --workspace
- [ ] npm run compat:oracle
- [ ] code-review (Standards + Spec)

## Log
- HH:MM [01] <what changed> — <how it was verified>
```

Rules:

- **Every task carries a Fan-out triage line.** Run `agents:fanout` first; the
  line and the `Wave` line must agree, and `items>=2, disjoint=yes` with
  `decision=serial` is rejected.
- **Every ticket row carries a file boundary.** No boundary, no dispatch.
- **Only the parent writes `progress.md`.** A subagent reports; it never edits
  the board.
- **Every subagent writes its own report file** —
  `.scratch/<slug>/agents/<owner>.md` — with findings, diff summary and the
  command output it ran. The message back to the parent carries the path plus
  the progress line only; the parent reads the file instead of asking for a
  transcript.
- **Every step that used a tool ends with exactly one progress line**, in
  Chinese, same format for parent and subagent:

  ```
  进度 [T<k>/<N> · <p>%] 项:<完成>/<总数> 文件:<n> 验证:<未跑|通过|失败(<检查>)> 阻塞:<无|原因>
  ```

  `Tk/N` is the ticket (or lane) index out of total tickets; `p` is percent of
  that ticket's acceptance items; `项` is items done / items total; `文件` counts
  files touched since task start; `阻塞` is `无` or ≤12 characters. Update the
  row and the log line whenever an acceptance item flips.

## 5. One verification gate, after everything lands

Development ends when every group reports done. Then, on the integrated tree:

1. **Only the parent runs the gate — never a lane.** After every lane has
   reported, the parent (or one dedicated verifier whose report the parent
   still re-runs) executes the gate in `progress.md`, in order. It opens with
   `npm run agents:audit -- <slug>` (every write has exactly one owner) and
   `npm run agents:check -- <slug>` (the board and every report are complete).
2. `code-review` runs both axes against the fixed point.
3. Verdict is written to `progress.md` as **`verified` | `partial` |
   `failed`**, with the failing command quoted. `partial`/`failed` go back to
   the owning ticket — never forward into new scope.
4. A subagent's own "it passes" is never evidence. Only a gate run on the
   merged tree counts, and it must be reproducible from a clean shell.

## 6. Calibration — what these rules are based on

They are not invented here; they are the common core of current practice, with
three deliberate deviations. Sources:

- Anthropic, [How we built our multi-agent research system](https://www.anthropic.com/research/multi-agent-research-system):
  orchestrator-worker; 3–5 parallel subagents; brief each subagent with
  objective, output format, tool guidance and boundaries or they duplicate and
  drift; subagent output to files to avoid the "game of telephone";
  checkpoints and end-state evaluation; 15× token cost; **most coding tasks
  have fewer truly parallelizable parts than research**.
- Cognition, [Don't build multi-agents](https://cognition.com/blog/dont-build-multi-agents):
  share context, and actions carry implicit decisions — isolated parallel
  writers produce inconsistent work; a single-threaded agent is the reliable
  default.
- Anthropic, [Building effective agents](https://www.anthropic.com/research/building-effective-agents):
  parallelization is *sectioning* of independent subtasks; orchestrator-workers
  for unpredictable decomposition; evaluator-optimizer when criteria are clear;
  keep the simplest structure that works.
- GitHub, [Spec Kit](https://github.com/github/spec-kit): spec → plan → tasks →
  implement → **converge**, artifacts on disk, each stage reviewed before the
  next; converge loops until the verdict is `Converged`.

Deviations, stated so they are reviewable:

1. **Parallel code writing is allowed** (§3), where Cognition argues against
   it. The three gates — contract written first, disjoint file ownership,
   single integration gate — are the mitigation. Drop a wave back to serial the
   moment two slices need one file or one shared signature.
2. **Granularity is capped by collision and verification cost**, not
   maximised. Anthropic's token multiplier means a finer split that no one can
   verify costs more than it saves.
3. **Per-step progress lines** are this repo's addition. They are the
   observability that Anthropic asks for ("agents need ground truth at each
   step") made cheap enough to survive 300 tool calls.

## 7. Search routing

Pick the tool by the **shape of the question**, not by habit.

| Question | Use | Do not |
|---|---|---|
| Where is a symbol declared? | `codegraph search <name>`, then `node` | `grep -rn "pub fn x"` |
| Who calls it? | `codegraph callers` | `grep -rn "x("` |
| What does changing it reach? | `codegraph impact` | reading files until confident |
| How does A reach B? | `codegraph trace A B` | reading files in call order |
| Which files does this task touch? | `codegraph context task="…"` | guessing directories |
| Literal text: error message, config key, doc number, `TODO` | `grep`, narrowed with `include`/`path` | codegraph — declarations only |
| Find files by path | `glob` | `find` through bash |
| Sweep many files and report a conclusion | `subagent` | twenty sequential greps |
| Filter another command's output, or search a line range | `bash` + `grep` | native `grep` (no range parameter) |
| The same question in the PocketBase oracle | `codegraph` with `project_path` on the oracle checkout | `cd ../pocketbase && grep` |

- One structural question, one `codegraph` call. Three greps to locate one
  symbol means stop and switch.
- Run `codegraph_index` once on a fresh checkout; re-indexing is cheap.
- `.codegraph/` is local and gitignored — never commit it.
- codegraph knows static declarations only: reflection, string-built keys,
  JSON/YAML references, generated files and shell scripts still need `grep`.
- It resolves free-function calls across files, but **receiver calls
  (`app.method()`) and field reads are not edges**. "none in the index" does
  not mean "nobody calls it": grep the call shape (`\.method\(`,
  `\.field\b`).

## 8. Compatibility oracle

PocketBase v0.42.3 is the oracle (see CONTEXT.md). The checkout is
`../pocketbase` by default, overridable with `PB_ROOT`; `tools/compat/oracle.mjs`
resolves the same default. When comparing behaviour, cite `file:line` on both
the Rust and the Go side instead of paraphrasing either.

## 9. Disk hygiene

Test iteration leaks disk outside git: an interrupted build leaves `*.rcgu.o`
orphans under `target/debug/deps`, and every integration-test process leaves a
`ferrobase-*` directory in `$TMPDIR`. Left alone this is ~130G/day on this
machine. **There is no wrapper script and no hook — you keep it clean.**

Check at the end of a task, or as soon as the data volume drops below **200G**
free or `du -sh target` passes **80G**:

```bash
df -h /System/Volumes/Data
find target/debug/deps -maxdepth 1 -name '*.rcgu.o' | wc -l
ls "${TMPDIR:-/tmp}" | grep -c '^ferrobase-'
pgrep -f 'cargo (build|test|check|clippy)'    # must be empty before deleting
```

Then delete the two zero-cost leaks:

```bash
find target/debug/deps -maxdepth 1 -name '*.rcgu.o' -delete
find "${TMPDIR:-/tmp}" -maxdepth 1 -type d -name 'ferrobase-*' -mmin +60 -exec rm -rf {} +
```

- **Judgment, not a blind sweep.** Read the counts first, keep `ferrobase-*`
  directories younger than an hour, and never delete while a build is running —
  that is the live run's scratch space.
- Never delete `*.rlib` / `*.rmeta` / `*.d` from `target/debug/deps`, and never
  `rm -rf target` as "cleanup": that is `cargo clean`, a deliberate full
  rebuild, not tidy-up.
- Never touch the oracle checkout (`../pocketbase`).
- `du` over-reports these objects (rustc hardlinks them); dedupe by inode
  before quoting a size — the runbook has the one-liner.
- A large `$TMPDIR/ferrobase-*` population is a **test bug** (a `TempDir` that
  is not unwound), not only an ops chore.
- Report what you deleted and the free space gained.

Full runbook, measurements and prevention:
[docs/agents/disk-hygiene.md](docs/agents/disk-hygiene.md).