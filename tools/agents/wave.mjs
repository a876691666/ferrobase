#!/usr/bin/env node
/**
 * Make the parallel-wave contract checkable instead of aspirational.
 *
 * AGENTS.md §2/§3 say a fan-out wave must declare one owner, one file
 * boundary, one acceptance command and one report path per lane, and that the
 * parent writes that contract single-threaded *before* dispatching. This
 * script turns those sentences into an exit code:
 *
 *   node tools/agents/wave.mjs plan <slug>
 *       Validate `.scratch/<slug>/wave-plan.json` before any subagent is
 *       dispatched: 2–5 lanes, unique owners, disjoint boundaries, every lane
 *       carries objective + boundary + command + report. Exit 1 on violation.
 *
 *   node tools/agents/wave.mjs verify <slug>
 *       After the wave lands, check `.scratch/<slug>/progress.md` and every
 *       lane report: boundary present on every row, evidence present on every
 *       done row, a report file for every subagent owner, no forbidden command
 *       fenced as executed (`git commit`, `cargo test --workspace`, …).
 *
 *   node tools/agents/wave.mjs snapshot <slug>
 *       At task start, record the dirty tree into
 *       `.scratch/<slug>/baseline.json` (path + status + blob hash). Without
 *       it `audit` cannot tell this task's writes from the previous wave's.
 *
 *   node tools/agents/wave.mjs audit <slug>
 *       Compare the working tree with the snapshot and attribute every write:
 *       a lane boundary, `plan.parent`, or nothing. Unattributed writes and
 *       two-owner files are failures — that is how "out of boundary is out of
 *       contract" becomes provable instead of self-reported.
 *
 *   node tools/agents/wave.mjs brief <slug> <owner>
 *       Render the ready-to-paste subagent prompt from the plan. This is the
 *       only supported way to brief a lane, so the prompt and the checked
 *       contract cannot drift.
 *
 * Plan file shape (`.scratch/<slug>/wave-plan.json`):
 *
 *   {
 *     "wave": 1,
 *     "lanes": [
 *       {
 *         "id": "01",
 *         "owner": "lane-filter",
 *         "objective": "Filter parser + SQL renderer, no resolver changes",
 *         "boundary": ["crates/ferrobase-filter/src/**"],
 *         "command": "cargo test -p ferrobase-filter",
 *         "forbidden": ["Cargo.toml"],
 *         "report": ".scratch/<slug>/agents/lane-filter.md"
 *       }
 *     ],
 *     "parent": ["AGENTS.md", "package.json", "tools/agents/**"]
 *   }
 *
 * `plan.parent` (optional) lists the paths the parent itself writes, so `audit`
 * can tell a parent's integration edits from a lane escaping its box. It must
 * not overlap a lane boundary — one writer per path.
 *
 * Boundaries are prefix globs only (`dir/**`, `dir/`); anything after the
 * first `*` or `{` is ignored when testing overlap. That is deliberate: the
 * check must be decidable, so lanes declare prefixes, not clever patterns.
 *
 * Exit codes: 0 pass (warnings allowed), 1 a hard violation, 2 usage error.
 * Node built-ins only; reads and writes nothing except stdout, the snapshot
 * file, and read-only git queries.
 */

import { execFileSync } from 'node:child_process';
import fs from 'node:fs';
import path from 'node:path';
import process from 'node:process';
import { fileURLToPath } from 'node:url';

const ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '../..');
const MAX_LANES = 5;
const MIN_LANES = 2;
const PARENT = 'parent';
const STATUSES = new Set(['todo', 'doing', 'done', 'blocked']);

/** The commands AGENTS.md §3/§5 forbid inside a parallel wave. */
const FORBIDDEN_COMMAND = new RegExp(
  '^(?:git\\s+(?:commit|worktree|stash|reset|checkout\\s+-b)\\b' +
    '|cargo\\s+(?:fmt\\s+--all|test\\s+--workspace|clippy\\s+--workspace|fix)\\b' +
    '|npm\\s+run\\s+(?:compat:oracle|agents:[a-z]+)\\b' +
    '|node\\s+tools/agents/wave\\.mjs\\b' +
    '|code-review\\b)',
);

const PROGRESS_LINE = /进度\s*\[T\d+\s*\/\s*\d+\s*·\s*\d+%/;

function usage() {
  return [
    'Usage: node tools/agents/wave.mjs <command> <slug> [owner]',
    '       (check is an alias of plan)',
    '',
    '  fanout   <slug>          count tickets, readiness and the largest disjoint group (task start)',
    '  plan     <slug>          validate .scratch/<slug>/wave-plan.json (before dispatch)',
    '  verify   <slug>          validate progress board + reports (after landing)',
    '  snapshot <slug> [--force]  record the current dirty tree as baseline.json (task start)',
    '  audit    <slug>          attribute every write since the snapshot to a lane or parent',
    '  brief    <slug> <owner>  render the lane brief from the plan',
    '',
    'Exit codes: 0 pass, 1 violation, 2 usage error.',
  ].join('\n');
}

function rel(root, file) {
  return path.relative(root, file).split(path.sep).join('/');
}

function readPlan(root, slug) {
  const file = path.join(root, '.scratch', slug, 'wave-plan.json');
  let raw;
  try {
    raw = fs.readFileSync(file, 'utf8');
  } catch {
    return { file, plan: null, error: `missing ${rel(root, file)} (a fan-out wave must declare its plan first)` };
  }
  try {
    return { file, plan: JSON.parse(raw), error: null };
  } catch (error) {
    return { file, plan: null, error: `${rel(root, file)}: ${error.message}` };
  }
}

/** Strip a boundary to its directory prefix; only `*`/`{` matter. */
export function boundaryPrefix(pattern) {
  let value = String(pattern).trim().replace(/`/g, '').replace(/\\/g, '/');
  if (value.startsWith('./')) value = value.slice(2);
  const cut = value.search(/[*{]/);
  if (cut >= 0) value = value.slice(0, cut);
  return value.replace(/\/+$/, '');
}

function segments(prefix) {
  return prefix.split('/').filter(Boolean);
}

/** Does a boundary glob claim this repo-relative file? */
export function covers(pattern, file) {
  const prefix = boundaryPrefix(pattern);
  const target = String(file).replace(/\\/g, '/').replace(/^\.\//, '');
  if (!prefix) return false;
  return target === prefix || target.startsWith(`${prefix}/`);
}

/** Paths only the parent may touch; a lane boundary claiming them is a bug. */
function isProtected(prefix, slug) {
  const parentOnly = [
    'Cargo.toml',
    'Cargo.lock',
    `.scratch/${slug}/progress.md`,
    `.scratch/${slug}/wave-plan.json`,
    `.scratch/${slug}/baseline.json`,
  ];
  const hit = parentOnly.find((file) => covers(prefix, file));
  if (!hit) return null;
  return `${hit} is parent-only`;
}

/** Two prefix globs collide when one is a path-segment prefix of the other. */
export function overlaps(left, right) {
  const a = segments(boundaryPrefix(left));
  const b = segments(boundaryPrefix(right));
  const shared = Math.min(a.length, b.length);
  for (let index = 0; index < shared; index += 1) {
    if (a[index] !== b[index]) return false;
  }
  return true;
}

function checkBoundary(root, slug, lane, errors, warnings) {
  if (typeof lane.boundary === 'string') lane.boundary = [lane.boundary];
  if (!Array.isArray(lane.boundary) || lane.boundary.length === 0) {
    errors.push(`lane ${lane.id ?? '?'} has no boundary (one glob per owned path)`);
    return;
  }
  for (const pattern of lane.boundary) {
    if (typeof pattern !== 'string' || pattern.trim() === '') {
      errors.push(`lane ${lane.id ?? '?'} has an empty boundary entry`);
      continue;
    }
    const raw = pattern.replace(/`/g, '').trim();
    if (path.isAbsolute(raw) || raw.split('/').includes('..')) {
      errors.push(`lane ${lane.id} boundary "${raw}" must be repo-relative and must not contain ..`);
      continue;
    }
    const prefix = boundaryPrefix(raw);
    const [top] = segments(prefix);
    if (!top) {
      errors.push(`lane ${lane.id} boundary "${raw}" has no path prefix`);
      continue;
    }
    const protectedReason = isProtected(prefix, slug);
    if (protectedReason) {
      errors.push(`lane ${lane.id} boundary "${raw}" is not a lane path: ${protectedReason}`);
      continue;
    }
    if (!fs.existsSync(path.join(root, top))) {
      errors.push(`lane ${lane.id} boundary "${raw}" starts with "${top}", which does not exist at repo root`);
      continue;
    }
    const absolute = path.join(root, prefix);
    if (!fs.existsSync(absolute)) {
      warnings.push(`lane ${lane.id} boundary "${raw}" does not exist yet (fine for new files, check the spelling)`);
    }
  }
}

/**
 * Validate a parsed plan. Pure apart from reading the filesystem for boundary
 * sanity; returns { errors, warnings, lanes } so tests and `verify` can share
 * the same rules.
 */
export function validatePlan(plan, { root, slug }) {
  const errors = [];
  const warnings = [];
  if (plan === null || typeof plan !== 'object' || Array.isArray(plan)) {
    return { errors: [`${slug}: plan must be a JSON object`], warnings, lanes: [] };
  }
  if (plan.wave !== undefined && !Number.isInteger(plan.wave)) {
    errors.push(`${slug}: "wave" must be an integer`);
  }
  const lanes = plan.lanes;
  if (!Array.isArray(lanes)) {
    return { errors: [`${slug}: "lanes" must be an array`], warnings, lanes: [] };
  }
  if (lanes.length < MIN_LANES || lanes.length > MAX_LANES) {
    errors.push(
      `${slug}: ${lanes.length} lanes — a wave is ${MIN_LANES}..${MAX_LANES} lanes; ` +
        'one lane is serial work, more than five needs another wave with its own plan',
    );
  }

  const owners = new Map();
  const ids = new Map();
  lanes.forEach((lane, index) => {
    if (lane === null || typeof lane !== 'object' || Array.isArray(lane)) {
      errors.push(`lane #${index + 1} must be an object`);
      return;
    }
    const tag = lane.id ?? `#${index + 1}`;
    if (typeof lane.id !== 'string' || lane.id.trim() === '') {
      errors.push(`lane #${index + 1} needs a string "id"`);
    } else if (ids.has(lane.id)) {
      errors.push(`duplicate lane id "${lane.id}"`);
    } else {
      ids.set(lane.id, index);
    }
    if (typeof lane.owner !== 'string' || lane.owner.trim() === '') {
      errors.push(`lane ${tag} needs a non-empty "owner"`);
    } else if (owners.has(lane.owner)) {
      errors.push(`owner "${lane.owner}" appears twice — one owner, one lane`);
    } else {
      owners.set(lane.owner, index);
    }
    if (typeof lane.objective !== 'string' || lane.objective.trim() === '') {
      errors.push(`lane ${tag} needs an "objective" (the one sentence the subagent optimises)`);
    }
    if (typeof lane.command !== 'string' || lane.command.trim() === '') {
      errors.push(`lane ${tag} needs a "command" that proves the lane alone`);
    } else if (FORBIDDEN_COMMAND.test(lane.command.trim().replace(/^\$\s+/, ''))) {
      errors.push(
        `lane ${tag} command "${lane.command.trim()}" belongs to the integration gate, not a lane ` +
          '(no --workspace / fmt --all / compat:oracle inside a wave)',
      );
    }
    if (lane.forbidden !== undefined && !Array.isArray(lane.forbidden)) {
      errors.push(`lane ${tag} "forbidden" must be an array when present`);
    }
    const expectedReport = `.scratch/${slug}/agents/${lane.owner ?? 'lane'}.md`;
    const report = lane.report ?? expectedReport;
    lane.report = report;
    if (typeof report !== 'string' || !report.startsWith(`.scratch/${slug}/agents/`) || !report.endsWith('.md')) {
      errors.push(`lane ${tag} report must be a .md file under .scratch/${slug}/agents/`);
    } else if (path.posix.basename(report) !== `${lane.owner ?? 'lane'}.md`) {
      errors.push(`lane ${tag} report must be named "${lane.owner}.md" — the board owner and the report file must match`);
    }
    checkBoundary(root, slug, lane, errors, warnings);
  });

  // Pairwise disjointness: the whole point of the check.
  for (let left = 0; left < lanes.length; left += 1) {
    for (let right = left + 1; right < lanes.length; right += 1) {
      const a = lanes[left];
      const b = lanes[right];
      if (!a || !b || !Array.isArray(a.boundary) || !Array.isArray(b.boundary)) continue;
      for (const patternA of a.boundary) {
        for (const patternB of b.boundary) {
          if (typeof patternA === 'string' && typeof patternB === 'string' && overlaps(patternA, patternB)) {
            errors.push(
              `boundaries collide: lane ${a.id} (${a.owner}) "${patternA}" ↔ ` +
                `lane ${b.id} (${b.owner}) "${patternB}" — merge the tickets or run them serially`,
            );
          }
        }
      }
    }
  }

  // The parent's own paths: declared so `audit` can attribute its integration
  // edits, and required to stay out of every lane's box (one writer per path).
  if (plan.parent !== undefined) {
    if (!Array.isArray(plan.parent)) {
      errors.push(`${slug}: "parent" must be an array of repo-relative prefixes`);
    } else {
      for (const pattern of plan.parent) {
        if (typeof pattern !== 'string' || pattern.trim() === '') {
          errors.push(`${slug}: empty "parent" entry`);
          continue;
        }
        const raw = pattern.replace(/`/g, '').trim();
        if (path.isAbsolute(raw) || raw.split('/').includes('..')) {
          errors.push(`${slug}: parent path "${raw}" must be repo-relative and must not contain ..`);
          continue;
        }
        for (const lane of lanes) {
          if (!Array.isArray(lane?.boundary)) continue;
          for (const lanePattern of lane.boundary) {
            if (typeof lanePattern === 'string' && overlaps(raw, lanePattern)) {
              errors.push(
                `${slug}: parent path "${raw}" overlaps lane ${lane.id} (${lane.owner}) "${lanePattern}" ` +
                  '— one writer per path',
              );
            }
          }
        }
      }
    }
  }

  // Writes that belong to a second session sharing this tree. Declared, never
  // whitelisted by glob: audit attributes them and warns, so they stay visible.
  if (plan.external !== undefined) {
    if (!Array.isArray(plan.external)) {
      errors.push(`${slug}: "external" must be an array of exact repo-relative paths`);
    } else {
      if (plan.external.length > 0 && (typeof plan.externalNote !== 'string' || plan.externalNote.trim() === '')) {
        errors.push(`${slug}: "externalNote" must name the other session that owns the external paths`);
      }
      for (const pattern of plan.external) {
        if (typeof pattern !== 'string' || pattern.trim() === '') {
          errors.push(`${slug}: empty "external" entry`);
          continue;
        }
        const raw = pattern.replace(/`/g, '').trim();
        if (path.isAbsolute(raw) || raw.split('/').includes('..')) {
          errors.push(`${slug}: external path "${raw}" must be repo-relative and must not contain ..`);
          continue;
        }
        const prefix = boundaryPrefix(raw);
        if (prefix === null || prefix === '') {
          errors.push(`${slug}: external path "${raw}" has no path prefix — declare a directory glob, not "**"`);
          continue;
        }
        for (const lane of lanes) {
          if (!Array.isArray(lane?.boundary)) continue;
          for (const lanePattern of lane.boundary) {
            if (typeof lanePattern === 'string' && overlaps(lanePattern, raw)) {
              errors.push(
                `${slug}: external path "${raw}" overlaps lane ${lane.id} (${lane.owner}) — ` +
                  'a path belongs to this task or to another session, not both',
              );
            }
          }
        }
      }
    }
  }

  return { errors, warnings, lanes };
}

/** Parse the `| # | Ticket | Owner | File boundary | Status | Evidence |` table. */
export function parseBoard(markdown) {
  const lines = markdown.split(/\r?\n/);
  const header = lines.findIndex((line) =>
    /^\|\s*#\s*\|\s*Ticket\s*\|\s*Owner\s*\|\s*File boundary\s*\|/.test(line),
  );
  if (header < 0) {
    return { rows: [], error: 'no ticket table (expected "| # | Ticket | Owner | File boundary | Status | Evidence |")' };
  }
  const rows = [];
  for (let index = header + 2; index < lines.length; index += 1) {
    const line = lines[index];
    if (!line.trim().startsWith('|')) break;
    const cells = line.split('|').slice(1, -1).map((cell) => cell.trim());
    if (cells.length < 6) continue;
    rows.push({
      id: cells[0],
      ticket: cells[1],
      owner: cells[2],
      boundary: cells[3],
      status: cells[4],
      evidence: cells[5],
      line: index + 1,
    });
  }
  return { rows, error: rows.length === 0 ? 'ticket table has no rows' : null };
}

/** `- Fan-out: items=6, disjoint=yes, decision=wave/1` — the triage line. */
export function parseFanout(markdown) {
  const match = /^-\s*Fan-out:\s*items=(\d+)\s*,\s*disjoint=(yes|no|unknown)\s*,\s*decision=(wave\/\d+|serial)\b/m.exec(markdown);
  if (!match) return null;
  return { items: Number(match[1]), disjoint: match[2], decision: match[3] };
}

function waveDeclaration(markdown) {
  const match = /^- Wave:\s*(.+)$/m.exec(markdown);
  return match ? match[1].trim() : null;
}

/**
 * Read the ticket files the same way `to-tickets` writes them: `Blocked by:`
 * and `File boundary:`. Only the local tracker has this shape.
 */
export function readTickets(root, slug) {
  const dir = path.join(root, '.scratch', slug, 'issues');
  if (!fs.existsSync(dir)) return [];
  const tickets = [];
  for (const name of fs.readdirSync(dir)) {
    if (!/^\d{2}-.+\.md$/.test(name)) continue;
    const text = fs.readFileSync(path.join(dir, name), 'utf8');
    const blocked = (/^\*\*Blocked by:\*\*\s*(.+)$/m.exec(text)?.[1] ?? '').trim();
    const rawBoundary = (/^\*\*File boundary:\*\*\s*(.+)$/m.exec(text)?.[1] ?? '').trim();
    const boundaries = rawBoundary
      .split(/[,，;；+、]/)
      .map((token) => token.trim().replace(/`/g, ''))
      .filter((token) => token !== '' && !/\s/.test(token));
    tickets.push({ id: name.slice(0, 2), name, blocked, boundaries });
  }
  return tickets;
}

/** The triage every task owes: how many items, how many ready, largest disjoint group. */
export function fanout({ root, slug }) {
  const tickets = readTickets(root, slug);
  if (tickets.length === 0) {
    // No issue files: fall back to the board, which is the only item list a
    // small task has. Readiness is unknown, disjointness is still computable.
    const boardFile = path.join(root, '.scratch', slug, 'progress.md');
    let rows = [];
    try {
      rows = parseBoard(fs.readFileSync(boardFile, 'utf8')).rows;
    } catch {
      rows = [];
    }
    const items = rows.map((row) => ({
      id: row.id,
      blocked: 'unknown',
      boundaries: row.boundary
        .split(/[,，;；+、]/)
        .map((token) => token.trim().replace(/`/g, ''))
        .filter((token) => token !== '' && !/\s/.test(token)),
    }));
    const withBoundary = items.filter((item) => item.boundaries.length > 0);
    return {
      total: items.length,
      ready: items.length,
      blocked: 0,
      unknownBoundary: items.length - withBoundary.length,
      group: disjointSubset(withBoundary),
      source: 'board',
    };
  }
  const ready = tickets.filter((ticket) => isReady(ticket.blocked));
  const withBoundary = ready.filter((ticket) => ticket.boundaries.length > 0);
  const group = disjointSubset(withBoundary);
  return {
    total: tickets.length,
    ready: ready.length,
    blocked: tickets.length - ready.length,
    unknownBoundary: ready.length - withBoundary.length,
    group,
    source: 'issues',
  };
}

/** `Blocked by: None — can start immediately` and friends. */
export function isReady(blocked) {
  return /^none\b/i.test(blocked) || /^(—|-|无)$/.test(blocked);
}

/** Greedy largest pairwise-disjoint subset (deterministic on file order). */
function disjointSubset(tickets) {
  const chosen = [];
  for (const ticket of tickets) {
    const collides = chosen.some((other) =>
      ticket.boundaries.some((left) => other.boundaries.some((right) => overlaps(left, right))),
    );
    if (!collides) chosen.push(ticket);
  }
  return chosen;
}

/** Find forked command lines inside fenced blocks in a report. */
export function scanReport(file, markdown) {
  const hits = [];
  let fenced = false;
  markdown.split(/\r?\n/).forEach((line, index) => {
    if (/^\s*```/.test(line)) {
      fenced = !fenced;
      return;
    }
    if (!fenced) return;
    const command = line.replace(/^\s*\$\s+/, '').trim();
    if (FORBIDDEN_COMMAND.test(command)) {
      hits.push(`${file}:${index + 1}: ${command}`);
    }
  });
  return hits;
}

function laneReport(root, slug, owner, plan) {
  const lane = plan?.lanes?.find((candidate) => candidate.owner === owner);
  return lane?.report ?? `.scratch/${slug}/agents/${owner}.md`;
}

/**
 * Board + report verification. Returns { errors, warnings, rows, reports }.
 * `check` results are folded in when a plan exists.
 */
export function verifyBoard({ root, slug }) {
  const errors = [];
  const warnings = [];
  const boardFile = path.join(root, '.scratch', slug, 'progress.md');
  let markdown;
  try {
    markdown = fs.readFileSync(boardFile, 'utf8');
  } catch {
    return { errors: [`missing ${rel(root, boardFile)}`], warnings, rows: [], reports: [] };
  }

  const declared = waveDeclaration(markdown);
  if (!declared) {
    errors.push(`${rel(root, boardFile)}: no "- Wave: serial" or "- Wave: wave/<n>" line — §2.1 decision missing`);
  }

  // Every task, not only waves, owes a triage: how many items, are they
  // disjoint, and therefore wave or serial.
  const triage = parseFanout(markdown);
  if (!triage) {
    errors.push(
      `${rel(root, boardFile)}: no "- Fan-out: items=<n>, disjoint=<yes|no>, decision=<wave/<n>|serial>" line — ` +
        'every task must triage parallelizability first (AGENTS.md §2.1)',
    );
  } else {
    const waveIsWave = Boolean(declared && /^wave\//.test(declared));
    const waveIsSerial = Boolean(declared && /^serial/.test(declared));
    if ((triage.decision === 'serial' && waveIsWave) || (triage.decision !== 'serial' && waveIsSerial)) {
      errors.push(
        `${rel(root, boardFile)}: Fan-out decision "${triage.decision}" contradicts "- Wave: ${declared}" — the two lines must agree`,
      );
    }
    if (triage.items >= 2 && triage.disjoint === 'yes' && triage.decision === 'serial') {
      errors.push(
        `${rel(root, boardFile)}: ${triage.items} items declared disjoint but decided serial — ` +
          'disjoint items must fan out (AGENTS.md §2.1)',
      );
    }
  }

  const board = parseBoard(markdown);
  if (board.error) errors.push(`${rel(root, boardFile)}: ${board.error}`);
  const rows = board.rows;

  if (declared && /^serial/.test(declared)) {
    const reason = declared.replace(/^serial\b/, '').replace(/^[\s—–-]+/, '').trim();
    if (rows.length >= 3 && reason === '') {
      errors.push(
        `${rel(root, boardFile)}: ${rows.length} tickets declared serial with no reason — ` +
          'write "- Wave: serial — <why this cannot be a wave>" (AGENTS.md §2.1)',
      );
    }
  }

  for (const row of rows) {
    if (!row.owner || row.owner === '—' || row.owner === '-') {
      errors.push(`${rel(root, boardFile)}:${row.line}: ticket ${row.id} has no owner`);
    }
    if (!row.boundary || row.boundary === '—' || row.boundary === '-') {
      errors.push(`${rel(root, boardFile)}:${row.line}: ticket ${row.id} has no file boundary — no boundary, no dispatch`);
    }
    if (!STATUSES.has(row.status)) {
      errors.push(`${rel(root, boardFile)}:${row.line}: ticket ${row.id} status "${row.status}" not one of ${[...STATUSES].join('/')}`);
    }
    if (row.status === 'done' && (!row.evidence || row.evidence === '—' || row.evidence === '-')) {
      errors.push(`${rel(root, boardFile)}:${row.line}: ticket ${row.id} is done with no evidence`);
    }
  }

  // A board that silently omits tickets is the failure evidence.md found:
  // 17 tickets, 0 rows. The ticket files are the plan; the board must cover them.
  const tickets = readTickets(root, slug);
  for (const ticket of tickets) {
    if (!rows.some((row) => row.id === ticket.id)) {
      errors.push(`${rel(root, boardFile)}: ticket ${ticket.id} (${ticket.name}) has no row — the board must cover every ticket`);
    }
  }
  for (const ticket of tickets) {
    if (ticket.boundaries.length === 0) {
      warnings.push(`${rel(root, boardFile)}: ticket ${ticket.id} has no parseable File boundary — parallelism cannot be checked`);
    }
  }

  if (triage && tickets.length > 0 && triage.items !== tickets.length) {
    warnings.push(
      `${rel(root, boardFile)}: Fan-out says items=${triage.items} but .scratch/${slug}/issues/ has ${tickets.length}`,
    );
  }
  if (triage) {
    const readyDisjoint = disjointSubset(tickets.filter((ticket) => isReady(ticket.blocked) && ticket.boundaries.length > 0));
    if (readyDisjoint.length >= 2 && triage.disjoint !== 'yes') {
      errors.push(
        `${rel(root, boardFile)}: tickets ${readyDisjoint.map((ticket) => ticket.id).join(', ')} are ready ` +
          `and disjoint per their files, but Fan-out says disjoint=${triage.disjoint}`,
      );
    }
    if (readyDisjoint.length >= 2 && triage.decision === 'serial') {
      errors.push(
        `${rel(root, boardFile)}: tickets ${readyDisjoint.map((ticket) => ticket.id).join(', ')} can run in ` +
          'parallel, but Fan-out decided serial — dispatch a wave (AGENTS.md §2.1)',
      );
    }
  }

  // The user's complaint, mechanised: tickets that are ready and provably
  // disjoint cannot be declared serial. A written reason does not override a
  // structural fact — merge the tickets or record the real blocker edge.
  if (declared && /^serial/.test(declared)) {
    const ready = tickets.filter((ticket) => isReady(ticket.blocked) && ticket.boundaries.length > 0);
    const parallelizable = disjointSubset(ready);
    if (parallelizable.length >= 2) {
      const ids = parallelizable.map((ticket) => ticket.id).join(', ');
      errors.push(
        `${rel(root, boardFile)}: tickets ${ids} are ready (Blocked by: None) and have disjoint ` +
          'File boundaries — serial is not allowed (AGENTS.md §2.1); fan out, merge them, or record the real blocker',
      );
    }
  }

  const { plan, error: planError } = readPlan(root, slug);
  if (plan && declared && /^serial/.test(declared)) {
    errors.push(
      `${rel(root, boardFile)}: board declares serial but .scratch/${slug}/wave-plan.json exists — ` +
        'delete the plan when falling back to serial',
    );
  }
  let lanes = [];
  if (plan) {
    const validation = validatePlan(plan, { root, slug });
    errors.push(...validation.errors);
    warnings.push(...validation.warnings);
    lanes = validation.lanes;
    // The board and the plan are two renderings of one contract; drift between
    // them is how the board starts lying about who owns what.
    for (const lane of lanes) {
      const row = rows.find((candidate) => candidate.id === lane.id);
      if (!row) {
        errors.push(`plan lane ${lane.id} (${lane.owner}) has no board row with that id`);
        continue;
      }
      if (row.owner !== lane.owner) {
        errors.push(`board row ${row.id} owner "${row.owner}" ≠ plan lane owner "${lane.owner}"`);
      }
      const tokens = row.boundary
        .split(/[,，;；+、]/)
        .map((token) => token.trim().replace(/`/g, ''))
        .filter(Boolean);
      const coversAll = lane.boundary.every((pattern) => tokens.some((token) => covers(pattern, token) || covers(token, pattern)));
      if (!coversAll) {
        warnings.push(
          `board row ${row.id} boundary "${row.boundary}" does not visibly match plan "${lane.boundary.join(', ')}"`,
        );
      }
    }
  } else if (declared && /^wave\//.test(declared)) {
    errors.push(`${rel(root, boardFile)}: board declares "${declared}" but ${planError}`);
  } else if (planError) {
    warnings.push(planError);
  }

  const plannedOwners = new Set(lanes.map((lane) => lane.owner));
  for (const lane of lanes) {
    if (rows.length > 0 && !rows.some((row) => row.owner === lane.owner)) {
      errors.push(`plan lane ${lane.id} owner "${lane.owner}" has no row on the board`);
    }
  }

  const reporters = [...new Set(rows.map((row) => row.owner))].filter(
    (owner) => owner && owner !== PARENT && owner !== '—' && owner !== '-',
  );
  const reports = [];
  for (const owner of reporters) {
    if (lanes.length > 0 && !plannedOwners.has(owner)) {
      warnings.push(`board owner "${owner}" is not in the wave plan`);
    }
    const relative = laneReport(root, slug, owner, plan);
    const file = path.join(root, relative);
    if (!fs.existsSync(file)) {
      errors.push(`owner "${owner}" has no report at ${relative} — a subagent's message is not evidence`);
      continue;
    }
    const text = fs.readFileSync(file, 'utf8');
    if (text.trim() === '') {
      errors.push(`${relative}: empty report — a zero-output subagent did not work`);
    }
    const lane = plan?.lanes?.find((candidate) => candidate.owner === owner);
    if (lane?.command && !text.includes(lane.command.trim())) {
      errors.push(`${relative}: missing its acceptance command "${lane.command.trim()}" — a report without it is a claim`);
    }
    reports.push(relative);
    if (!PROGRESS_LINE.test(text)) {
      errors.push(`${relative}: no progress line (进度 [T<k>/<N> · <p>%] …) — the report is not ground truth without it`);
    }
    errors.push(...scanReport(relative, text));
  }

  // A verified board with open rows or open gate items is a lie the next agent
  // will act on (evidence.md: hook-dx3/4 left "running/—" rows on verified).
  // Boards write this either as "- Verdict: verified" or "**verified**".
  const verdict = /^- Verdict:\s*(verified|partial|failed)/m.exec(markdown) ??
    /\*\*(verified|partial|failed)\*\*/m.exec(markdown);
  if (verdict && verdict[1] === 'verified') {
    for (const row of rows.filter((candidate) => candidate.status !== 'done')) {
      errors.push(`${rel(root, boardFile)}:${row.line}: verdict is verified but ticket ${row.id} is "${row.status}"`);
    }
    for (const item of [...markdown.matchAll(/^- \[ \] (.+)$/gm)].map((match) => match[1])) {
      errors.push(`${rel(root, boardFile)}: verdict is verified but gate item is unchecked: ${item}`);
    }
  }

  return { errors, warnings, rows, reports };
}

function git(root, args) {
  try {
    return execFileSync('git', args, { cwd: root, encoding: 'utf8', maxBuffer: 16 * 1024 * 1024 });
  } catch (error) {
    const detail = (error.stderr || '').toString().trim() || error.message;
    throw new Error(`git ${args.join(' ')} failed: ${detail}`);
  }
}

/** Working-tree entries as `{ code, path }`; untracked directories expanded.
 *  `-z` keeps paths with spaces literal instead of C-quoted. */
export function gitStatus(root) {
  const output = git(root, ['status', '--porcelain=v1', '-z', '-uall', '--no-renames']);
  return output
    .split('\0')
    .filter(Boolean)
    .map((record) => ({ code: record.slice(0, 2), path: record.slice(3) }));
}

function blobHash(root, file) {
  try {
    return git(root, ['hash-object', '--', file]).trim();
  } catch {
    return null;
  }
}

/** Record the tree as found, so a later audit can subtract prior waves.
 *  Refuses to overwrite an existing baseline: re-snapshotting mid-task would
 *  launder the writes already made. `--force` is an explicit reset. */
export function snapshot({ root, slug, force = false }) {
  const file = path.join(root, '.scratch', slug, 'baseline.json');
  if (!force && fs.existsSync(file)) {
    return { error: `${rel(root, file)} already exists — re-snapshotting would hide this task's writes (use --force to reset deliberately)` };
  }
  const entries = gitStatus(root).map(({ code, path: entry }) => ({ path: entry, code, hash: blobHash(root, entry) }));
  const head = (() => {
    try {
      return git(root, ['rev-parse', 'HEAD']).trim();
    } catch {
      return null;
    }
  })();
  fs.mkdirSync(path.dirname(file), { recursive: true });
  fs.writeFileSync(file, JSON.stringify({ takenAt: new Date().toISOString(), head, entries }, null, 2));
  return { file, entries, head };
}

/** Files whose status or content changed since the snapshot (deletions included). */
export function changedSince({ root, baseline }) {
  const before = new Map((baseline.entries ?? []).map((entry) => [entry.path, entry]));
  const now = gitStatus(root);
  const touched = new Set();
  for (const entry of now) {
    const previous = before.get(entry.path);
    if (!previous) {
      touched.add(entry.path);
      continue;
    }
    if (previous.code !== entry.code || previous.hash !== blobHash(root, entry.path)) {
      touched.add(entry.path);
    }
  }
  const currentPaths = new Set(now.map((entry) => entry.path));
  for (const [file, entry] of before) {
    // Already deleted before the snapshot: removing it is not this task's write.
    if (!currentPaths.has(file) && !entry.code.includes('D')) touched.add(file);
  }
  return [...touched].sort();
}

/**
 * Attribute every write since the snapshot to exactly one writer.
 * Failures: unattributed writes, a file claimed by two lanes, or a file claimed
 * by a lane and by `plan.parent`.
 */
export function audit({ root, slug }) {
  // A serial task has one writer by definition; there is nothing to attribute.
  const boardFile = path.join(root, '.scratch', slug, 'progress.md');
  let board = '';
  try {
    board = fs.readFileSync(boardFile, 'utf8');
  } catch {
    board = '';
  }
  if (/^- Wave:\s*serial\b/m.test(board)) {
    return { errors: [], warnings: [], assignments: [], skipped: 'serial task: every write belongs to the parent' };
  }

  const { plan, error } = readPlan(root, slug);
  if (!plan) return { errors: [error], warnings: [], assignments: [] };
  const validation = validatePlan(plan, { root, slug });
  if (validation.errors.length > 0) {
    return { errors: validation.errors, warnings: validation.warnings, assignments: [] };
  }
  const baselineFile = path.join(root, '.scratch', slug, 'baseline.json');
  let baseline;
  try {
    baseline = JSON.parse(fs.readFileSync(baselineFile, 'utf8'));
  } catch {
    return {
      errors: [`missing ${rel(root, baselineFile)} — run "wave.mjs snapshot ${slug}" at task start, before dispatch`],
      warnings: [],
      assignments: [],
    };
  }

  const errors = [];
  const warnings = [...validation.warnings];
  const assignments = [];
  let touched;
  try {
    touched = changedSince({ root, baseline });
  } catch (error) {
    return { errors: [error.message], warnings: [], assignments: [] };
  }
  const parentPaths = plan.parent ?? [];
  const external = plan.external ?? [];
  for (const filePath of touched) {
    // The scratch board is local state, verified by `verify` (reports, rows),
    // not a deliverable — git may not even track it.
    if (filePath.startsWith('.scratch/')) continue;
    if (external.some((pattern) => covers(pattern, filePath))) {
      assignments.push({ path: filePath, owner: 'external' });
      warnings.push(`${filePath}: declared external write — another session owns this file, not this task`);
      continue;
    }
    const laneHits = plan.lanes.filter((lane) => (lane.boundary ?? []).some((pattern) => covers(pattern, filePath)));
    const parentHits = parentPaths.filter((pattern) => covers(pattern, filePath));
    if (laneHits.length > 1) {
      errors.push(`${filePath} is claimed by lanes ${laneHits.map((lane) => lane.owner).join(', ')} — one writer per path`);
    } else if (laneHits.length === 1 && parentHits.length > 0) {
      errors.push(`${filePath} is claimed by lane ${laneHits[0].owner} and by plan.parent — one writer per path`);
    } else if (laneHits.length === 1) {
      assignments.push({ path: filePath, owner: laneHits[0].owner });
    } else if (parentHits.length > 0) {
      assignments.push({ path: filePath, owner: PARENT });
    } else {
      errors.push(`${filePath}: unattributed write — declare it in a lane boundary or plan.parent`);
    }
  }
  return { errors, warnings, assignments };
}

export function renderBrief(plan, lane, { slug }) {
  const total = plan.lanes.length;
  const index = plan.lanes.findIndex((candidate) => candidate.owner === lane.owner) + 1;
  const boundary = (lane.boundary ?? []).map((pattern) => `- ${pattern}`).join('\n');
  const forbidden = (lane.forbidden ?? []).map((item) => `- ${item}`).join('\n') || '- 见 AGENTS.md §3 全局禁令';
  return [
    `你负责 .scratch/${slug} 的票 ${lane.id}（wave ${plan.wave ?? 1}，lane ${index}/${total}）。`,
    '',
    '## 目标',
    lane.objective,
    '',
    '## 文件边界（只写这里，读不限）',
    boundary,
    '',
    '## 验收命令（在报告里贴原文输出）',
    '```bash',
    lane.command,
    '```',
    '',
    '## 禁止',
    forbidden,
    '- 不改边界外文件、不改 progress.md、不 git commit/worktree/stash/reset、不跑全量 fmt/test/clippy',
    '- 不跑门禁、不做评审：`agents:plan/check/audit/test`、`wave.mjs`、`code-review`、`cargo test --workspace` 都归 parent，全部 lane 交付后统一跑',
    '',
    '## 报告',
    `写到 ${lane.report}：改动摘要、每条验收命令的命令与结果、已知缺口。`,
    '不要复述全过程；parent 读文件，不读 transcript。',
    '',
    '## 回报',
    `只回：${lane.report} + 一行进度行。写完报告就停，不要顺手做全局验证——parent 负责统一门禁。`,
    `进度 [T${lane.id ?? index}/${total} · 100%] 项:<完成>/<总数> 文件:<n> 验证:<未跑|通过|失败(<检查>)> 阻塞:<无|原因>`,
  ].join('\n');
}

function printFanout(root, slug) {
  const { total, ready, blocked, unknownBoundary, group, source } = fanout({ root, slug });
  if (total === 0) {
    console.log('items: 0 — no issue files and no board rows. Triage by hand: one unit →');
    console.log('  - Fan-out: items=1, disjoint=no, decision=serial');
    return 0;
  }
  if (source === 'board') {
    console.log(`items: ${total} (from board rows — no issue files; readiness unknown)`);
  } else {
    console.log(`items: ${total} (ready ${ready}, blocked ${blocked}${unknownBoundary ? `, ${unknownBoundary} ready without a File boundary` : ''})`);
  }
  if (group.length >= 2) {
    console.log(`parallel group: ${group.map((ticket) => ticket.id).join(', ')} (${group.length} pairwise disjoint)`);
    console.log('recommendation: wave — dispatch 2–5 lanes, each brief from `plan` + `brief`');
  } else {
    console.log('parallel group: fewer than 2 — serial is the honest answer; still record the triage line');
  }
  return 0;
}

function printCheck(root, slug) {
  const { plan, file, error } = readPlan(root, slug);
  if (!plan) {
    console.error(`FAIL ${rel(root, file)}: ${error}`);
    return 1;
  }
  const { errors, warnings, lanes } = validatePlan(plan, { root, slug });
  if (!fs.existsSync(path.join(root, '.scratch', slug, 'baseline.json'))) {
    warnings.push('no baseline.json — run `wave.mjs snapshot <slug>` before dispatch, or audit will be blind');
  }
  for (const lane of lanes) {
    const boundary = (lane.boundary ?? []).join(', ');
    console.log(`  ${String(lane.id).padEnd(3)} ${String(lane.owner).padEnd(18)} ${boundary}  |  ${lane.command}`);
  }
  for (const warning of warnings) console.log(`WARN ${warning}`);
  for (const violation of errors) console.error(`FAIL ${violation}`);
  if (errors.length > 0) {
    console.error(`\n${errors.length} violation(s) — do not dispatch this wave.`);
    return 1;
  }
  console.log(`\nPASS ${rel(root, file)}: ${lanes.length} lanes, disjoint boundaries, contract complete.`);
  return 0;
}

function printVerify(root, slug) {
  const { errors, warnings, rows, reports } = verifyBoard({ root, slug });
  console.log(`board: .scratch/${slug}/progress.md — ${rows.length} rows, ${reports.length} report(s)`);
  for (const warning of warnings) console.log(`WARN ${warning}`);
  for (const violation of errors) console.error(`FAIL ${violation}`);
  if (errors.length > 0) {
    console.error(`\n${errors.length} violation(s) — the wave is not landed.`);
    return 1;
  }
  console.log('\nPASS: every row has an owner and a boundary, every subagent has a report, no forbidden command.');
  return 0;
}

function printBrief(root, slug, owner) {
  const { plan, error } = readPlan(root, slug);
  if (!plan) {
    console.error(`FAIL ${error}`);
    return 1;
  }
  const lane = plan.lanes?.find((candidate) => candidate.owner === owner);
  if (!lane) {
    console.error(`FAIL no lane with owner "${owner}" in .scratch/${slug}/wave-plan.json`);
    return 1;
  }
  const validation = validatePlan(plan, { root, slug });
  for (const warning of validation.warnings) console.error(`WARN ${warning}`);
  if (validation.errors.length > 0) {
    for (const violation of validation.errors) console.error(`FAIL ${violation}`);
    return 1;
  }
  console.log(renderBrief(plan, lane, { slug }));
  return 0;
}

function printSnapshot(root, slug, { force = false } = {}) {
  let result;
  try {
    result = snapshot({ root, slug, force });
  } catch (error) {
    console.error(`FAIL ${error.message}`);
    return 1;
  }
  console.log(`snapshot ${rel(root, result.file)}: ${result.entries.length} dirty entries, head ${result.head ?? '(no commit)'}`);
  return 0;
}

function printAudit(root, slug) {
  const { errors, warnings, assignments, skipped } = audit({ root, slug });
  if (skipped) {
    console.log(`SKIP ${skipped} (no wave-plan.json needed for a serial task).`);
    return 0;
  }
  for (const { path: filePath, owner } of assignments) {
    console.log(`  ${owner.padEnd(18)} ${filePath}`);
  }
  for (const warning of warnings) console.log(`WARN ${warning}`);
  for (const violation of errors) console.error(`FAIL ${violation}`);
  if (errors.length > 0) {
    console.error(`\n${errors.length} violation(s) — fix the plan/board before landing.`);
    return 1;
  }
  console.log(`\nPASS: ${assignments.length} write(s), each owned by exactly one lane or the parent.`);
  return 0;
}

export function main(argv, { root = ROOT } = {}) {
  const flags = argv.filter((argument) => argument.startsWith('--'));
  const [command, slug, owner] = argv.filter((argument) => !argument.startsWith('--'));
  if (!command || !slug || command === '--help' || command === '-h') {
    console.error(usage());
    return 2;
  }
  if (command === 'fanout') return printFanout(root, slug);
  if (command === 'plan' || command === 'check') return printCheck(root, slug);
  if (command === 'verify') return printVerify(root, slug);
  if (command === 'snapshot') return printSnapshot(root, slug, { force: flags.includes('--force') });
  if (command === 'audit') return printAudit(root, slug);
  if (command === 'brief') {
    if (!owner) {
      console.error('brief needs an owner: node tools/agents/wave.mjs brief <slug> <owner>');
      return 2;
    }
    return printBrief(root, slug, owner);
  }
  console.error(`unknown command "${command}"\n\n${usage()}`);
  return 2;
}

if (process.argv[1] && path.resolve(process.argv[1]) === fileURLToPath(import.meta.url)) {
  process.exitCode = main(process.argv.slice(2));
}