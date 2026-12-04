---
name: implement
description: "Implement a piece of work based on a spec or set of tickets."
disable-model-invocation: true
---

Implement the work described by the user in the spec or tickets.

## If you are a lane subagent

The brief is your authority, not this file. The parent renders it from
`.scratch/<slug>/wave-plan.json` with
`node tools/agents/wave.mjs brief <slug> <owner>`; it states the objective,
the file boundary, the one acceptance command, the forbidden list and the
report path.

- **Write only inside the boundary.** Reading anything is fine; a write
  outside is a voided lane. If the work needs a file outside it, stop and
  report the need — the parent re-scopes.
- **Run only your lane command.** `cargo test --workspace`, `cargo fmt --all`,
  `clippy --workspace` and `npm run compat:oracle` belong to the integration
  gate (AGENTS.md §3); running them inside a wave rewrites other lanes.
- **Never verify.** No `agents:fanout/plan/check/audit/test`, no `wave.mjs`, no
  `code-review`. Those are the parent's, run once after every lane reports
  (AGENTS.md §5). Your last command is your lane command; then write the report
  and stop.
- **No git, no review, no board.** No commit / branch / worktree / stash /
  reset, no `/code-review`, no edit to `progress.md`. AGENTS.md §3 has the
  full ban.
- **Report or it did not happen.** Write the report to the brief's path with
  the raw output of every command you ran, then reply with that path plus one
  progress line (AGENTS.md §4).

Use /tdd at the seams the ticket pre-agreed. Do not open a new seam inside a
lane.

## If you are the parent

Do not implement the wave yourself. Run the dispatch in AGENTS.md §2.1:
`fanout` → `snapshot` → `wave-plan.json` → board rows → `plan` → `brief` per
lane, then collect the reports. Review, commit, full-suite verification and
the verdict happen once, after every lane lands (AGENTS.md §5) — the parent
runs the gate, no lane does. Fall back to serial the moment two lanes need one
file or one shared signature, and delete the plan when you do.

## Single-agent work (no wave)

Implement the ticket, run its command (`cargo test -p <crate>` or the oracle
case the ticket names), then `/code-review` before committing.
