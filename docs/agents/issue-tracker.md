# Issue tracker (project-local)

The `ask-matt` flows expect an issue tracker to have been configured. In this
repo it is **local files, not an external service** — the "local files" mode
`to-tickets` describes. No setup skill is needed, and there is no API, CLI or
label configuration to fetch.

## Where tickets live

`.scratch/<feature-slug>/issues/<NN>-<slug>.md` — one file per ticket, numbered
from `01` in dependency order (blockers first). The per-ticket template lives in
`.dsh/skills/to-tickets/SKILL.md` §5; do not invent a second one.

Fields the parallel flow depends on: `Owner`, `File boundary` (glob),
`Acceptance command`, `Seams`. `File boundary` is the only field allowed to
contain a path. Subagent reports live at
`.scratch/<feature>/agents/<owner>.md`; `npm run agents:check -- <feature>`
verifies the board and the reports, and the progress-line format is AGENTS.md
§4.

## Operations the flows ask for

| Operation | How |
|---|---|
| list ready tickets | `ls .scratch/<feature>/issues/`, then read the `Status:` line |
| fetch one ticket | `read .scratch/<feature>/issues/NN-*.md` |
| publish a ticket | write the file — **parent agent only** |
| blocking edges | the ticket's `Blocked by:` line, by ticket number |
| claim / in progress | `Status: in-progress` |
| close a ticket | tick its acceptance boxes and set `Status: done` — never delete the file |

Status vocabulary: `ready-for-agent` → `in-progress` → `done` (or `blocked`,
with the blocker named in the file).

## Relationship to the other artifacts

- The live board for a task is `.scratch/<feature>/progress.md`; see AGENTS.md
  §4. Tickets are the *plan*, `progress.md` is the *state*, and only the parent
  writes either.
- A ticket is closed only by evidence — its `Acceptance command` run with the
  output quoted in the report, or the integration gate in AGENTS.md §5. "The subagent said it worked" is not
  a closure.
- `.scratch/` is scratch state: no release artifact and no code may reference
  it.