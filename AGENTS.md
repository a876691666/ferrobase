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
full hook/parity wave = 5+ agents with an explicit ownership table. Fanning
out a 5-minute edit into 6 agents is a defect, not diligence.

## 3. Parallelism: one checkout, shared working tree, no worktrees

All agents work in **this checkout at the same cwd**, in the same working
tree. This is deliberate — and it is only safe with the ownership rules below.
Lane ownership (who writes which paths) is
[docs/parallel-plan.md](docs/parallel-plan.md); its per-lane hard rules win on
specifics, the invariants here are the summary.

- **Forbidden in a dev subagent:** `git worktree`, `git checkout -b`,
  `git stash`, `git commit`, `git reset`, `cargo fmt --all`, `cargo fix`,
  editing `Cargo.toml`/`Cargo.lock`, editing `.scratch/<slug>/progress.md`,
  or editing any file outside its assigned boundary.
- **Only development inside a parallel group.** No review, no verification, no
  "while I'm here" refactors, no doc sweeps: those would write across
  boundaries.
- **Always absolute paths**; never `cd` out of the checkout.
- **Format/test scope:** inside the group, `cargo fmt -p <crate>` and
  `cargo test -p <crate>` / one test file only. Full `cargo fmt --all`,
  `cargo test --workspace`, `clippy --workspace` and the oracle belong to the
  integration gate — concurrent runs rewrite other lanes' files and contend on
  `target/`, hiding each other's breakage.
- **Cap:** 3–5 concurrent dev subagents per wave (`subagent` calls in one
  message, or one `workflow` phase). More than 5 → another wave with its own
  ownership table.
- **Before fan-out, the parent writes the contract single-threaded**: the
  ticket files, the trait/type signatures both sides must agree on, and the
  acceptance commands. Decisions made only inside one subagent's head are the
  documented cause of divergent parallel work (§6).

## 4. Progress: one file per task, one line per tool call

**At task start, before reading code**, create
`.scratch/<feature-slug>/progress.md` from this shape:

```markdown
# <task> — progress
- Goal: <one sentence, the user's words where possible>
- Baseline: <commit sha>   Branch: <branch>
- Tickets: .scratch/<slug>/issues/
- Started: <HH:MM>

| # | Ticket | Owner | File boundary | Status | Evidence |
|---|--------|-------|---------------|--------|----------|
| 01 | … | parent | crates/a/src/x.rs | todo | — |

## Verification gate
- [ ] cargo fmt --all -- --check
- [ ] cargo clippy --workspace --all-targets -- -D warnings
- [ ] cargo test --workspace
- [ ] npm run compat:oracle
- [ ] code-review (Standards + Spec)

## Log
- HH:MM [01] <what changed> — <how it was verified>
```

Rules:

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

  `Tk/N` is the ticket index out of total tickets; `p` is percent of that
  ticket's acceptance items; `项` is items done / items total; `文件` counts
  files touched since task start; `阻塞` is `无` or ≤12 characters. Update the
  row and the log line whenever an acceptance item flips.

## 5. One verification gate, after everything lands

Development ends when every group reports done. Then, on the integrated tree:

1. The parent (or one dedicated verifier subagent whose report the parent
   still re-runs) executes the gate in `progress.md`, in order.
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