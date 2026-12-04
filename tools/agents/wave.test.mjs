/**
 * Tests for tools/agents/wave.mjs — the plan/report contract behind AGENTS.md
 * §2/§3. Run with `node --test tools/agents/`.
 *
 * Every case builds a throwaway repo root so the checks see real paths; no
 * test reads this checkout's .scratch.
 */

import assert from 'node:assert/strict';
import { execFileSync } from 'node:child_process';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import test from 'node:test';

import {
  audit,
  boundaryPrefix,
  fanout,
  covers,
  main,
  overlaps,
  parseBoard,
  renderBrief,
  snapshot,
  validatePlan,
  verifyBoard,
} from './wave.mjs';

function makeRoot() {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'wave-test-'));
  for (const dir of ['crates/ferrobase-filter/src', 'crates/ferrobase-auth/src', '.scratch/demo/agents']) {
    fs.mkdirSync(path.join(root, dir), { recursive: true });
  }
  return root;
}

function lane(overrides = {}) {
  return {
    id: '01',
    owner: 'lane-filter',
    objective: 'Filter parser plus SQL renderer, no resolver changes',
    boundary: ['crates/ferrobase-filter/**'],
    command: 'cargo test -p ferrobase-filter',
    report: '.scratch/demo/agents/lane-filter.md',
    ...overrides,
  };
}

function validPlan() {
  return {
    wave: 1,
    lanes: [lane(), lane({ id: '02', owner: 'lane-auth', boundary: ['crates/ferrobase-auth/**'], report: '.scratch/demo/agents/lane-auth.md', command: 'cargo test -p ferrobase-auth' })],
  };
}

function writePlan(root, plan) {
  fs.writeFileSync(path.join(root, '.scratch/demo/wave-plan.json'), JSON.stringify(plan, null, 2));
}

const BOARD = [
  '# demo — progress',
  '- Wave: wave/1 (lane-filter, lane-auth)',
  '- Fan-out: items=2, disjoint=yes, decision=wave/1',
  '',
  '| # | Ticket | Owner | File boundary | Status | Evidence |',
  '|---|--------|-------|---------------|--------|----------|',
  '| 01 | filter | lane-filter | `crates/ferrobase-filter/**` | done | cargo test -p ferrobase-filter 绿 |',
  '| 02 | auth | lane-auth | `crates/ferrobase-auth/**` | done | cargo test -p ferrobase-auth 绿 |',
  '',
].join('\n');

function writeBoard(root, text = BOARD) {
  fs.writeFileSync(path.join(root, '.scratch/demo/progress.md'), text);
}

const LANE_COMMAND = {
  'lane-filter': 'cargo test -p ferrobase-filter',
  'lane-auth': 'cargo test -p ferrobase-auth',
};

function writeReport(root, owner, text) {
  const body =
    text ??
    `报告\n\n\`\`\`bash\n$ ${LANE_COMMAND[owner] ?? 'cargo test -p demo'}\n\`\`\`\n\n` +
      '进度 [T1/2 · 100%] 项:4/4 文件:2 验证:通过(cargo test) 阻塞:无\n';
  fs.writeFileSync(path.join(root, '.scratch/demo/agents', `${owner}.md`), body);
}

test('boundary prefixes and overlap are segment-aware', () => {
  assert.equal(boundaryPrefix('crates/a/src/**.rs'), 'crates/a/src');
  assert.equal(boundaryPrefix('`./crates/a/**`'), 'crates/a');
  assert.equal(overlaps('crates/a/**', 'crates/a/src/x.rs'), true);
  assert.equal(overlaps('crates/a/**', 'crates/ab/**'), false);
  assert.equal(overlaps('crates/a/src/**', 'crates/a/tests/**'), false);
});

test('a complete plan with disjoint lanes passes', () => {
  const root = makeRoot();
  const { errors } = validatePlan(validPlan(), { root, slug: 'demo' });
  assert.deepEqual(errors, []);
});

test('colliding lanes are rejected with both patterns named', () => {
  const root = makeRoot();
  const plan = validPlan();
  plan.lanes[1].boundary = ['crates/ferrobase-filter/src/parser.rs'];
  const { errors } = validatePlan(plan, { root, slug: 'demo' });
  assert.ok(errors.some((error) => /collide/.test(error) && /lane-filter/.test(error)), errors.join('\n'));
});

test('a wave is 2..5 lanes', () => {
  const root = makeRoot();
  const tooMany = { wave: 1, lanes: Array.from({ length: 6 }, (_, index) => lane({ id: String(index + 1).padStart(2, '0'), owner: `lane-${index}`, boundary: [`crates/lane-${index}/**`] })) };
  const single = { wave: 1, lanes: [lane()] };
  assert.ok(validatePlan(tooMany, { root, slug: 'demo' }).errors.some((error) => /another wave/.test(error)));
  assert.ok(validatePlan(single, { root, slug: 'demo' }).errors.some((error) => /serial work/.test(error)));
});

test('duplicate owners, absolute boundaries and .. are rejected', () => {
  const root = makeRoot();
  const plan = validPlan();
  plan.lanes[1].owner = 'lane-filter';
  plan.lanes[1].boundary = ['/etc/passwd'];
  const errors = validatePlan(plan, { root, slug: 'demo' }).errors.join('\n');
  assert.match(errors, /owner "lane-filter" appears twice/);
  assert.match(errors, /repo-relative/);

  const escape = validPlan();
  escape.lanes[0].boundary = ['../../outside/**'];
  assert.ok(validatePlan(escape, { root, slug: 'demo' }).errors.some((error) => /must not contain \.\./.test(error)));
});

test('every lane must carry objective, command and an agents/ report path', () => {
  const root = makeRoot();
  const plan = validPlan();
  plan.lanes[0].objective = '   ';
  plan.lanes[0].command = '';
  plan.lanes[0].report = 'reports/lane-filter.md';
  const errors = validatePlan(plan, { root, slug: 'demo' }).errors.join('\n');
  assert.match(errors, /needs an "objective"/);
  assert.match(errors, /needs a "command"/);
  assert.match(errors, /report must be a \.md file under \.scratch\/demo\/agents\//);
});

test('board parsing keeps line numbers for actionable failures', () => {
  const root = makeRoot();
  const { rows, error } = parseBoard(BOARD);
  assert.equal(error, null);
  assert.equal(rows.length, 2);
  assert.equal(rows[0].owner, 'lane-filter');
  assert.equal(rows[0].line, 7);
  void root;
});

test('verify passes when board, plan and reports agree', () => {
  const root = makeRoot();
  writePlan(root, validPlan());
  writeBoard(root);
  writeReport(root, 'lane-filter');
  writeReport(root, 'lane-auth', '报告\n\n```bash\n$ cargo test -p ferrobase-auth\n```\n\n进度 [T2/2 · 100%] 项:4/4 文件:1 验证:通过(cargo test) 阻塞:无\n');
  const { errors } = verifyBoard({ root, slug: 'demo' });
  assert.deepEqual(errors, []);
});

test('a done row without evidence fails', () => {
  const root = makeRoot();
  writePlan(root, validPlan());
  writeBoard(root, BOARD.replace('| cargo test -p ferrobase-auth 绿 |', '| — |'));
  writeReport(root, 'lane-filter');
  writeReport(root, 'lane-auth');
  const { errors } = verifyBoard({ root, slug: 'demo' });
  assert.ok(errors.some((error) => /done with no evidence/.test(error)), errors.join('\n'));
});

test('a row without a file boundary fails — no boundary, no dispatch', () => {
  const root = makeRoot();
  writePlan(root, validPlan());
  writeBoard(root, BOARD.replace('| `crates/ferrobase-auth/**` |', '| — |'));
  writeReport(root, 'lane-filter');
  writeReport(root, 'lane-auth');
  const { errors } = verifyBoard({ root, slug: 'demo' });
  assert.ok(errors.some((error) => /no file boundary/.test(error)), errors.join('\n'));
});

test('a subagent owner with no report file fails', () => {
  const root = makeRoot();
  writePlan(root, validPlan());
  writeBoard(root);
  writeReport(root, 'lane-filter');
  const { errors } = verifyBoard({ root, slug: 'demo' });
  assert.ok(errors.some((error) => /has no report at \.scratch\/demo\/agents\/lane-auth\.md/.test(error)), errors.join('\n'));
});

test('a claimed wave without a plan file fails; a serial board does not', () => {
  const root = makeRoot();
  writeBoard(root);
  writeReport(root, 'lane-filter');
  const claimed = verifyBoard({ root, slug: 'demo' });
  assert.ok(
    claimed.errors.some((error) => /declares "wave\/1/.test(error) && /but missing/.test(error)),
    claimed.errors.join('\n'),
  );

  const serial = makeRoot();
  const serialBoard = BOARD.replace('- Wave: wave/1 (lane-filter, lane-auth)', '- Wave: serial')
    .replace('- Fan-out: items=2, disjoint=yes, decision=wave/1', '- Fan-out: items=2, disjoint=no, decision=serial')
    .replace('| lane-filter |', '| parent |')
    .replace('| lane-auth |', '| parent |');
  writeBoard(serial, serialBoard);
  const { errors } = verifyBoard({ root: serial, slug: 'demo' });
  assert.deepEqual(errors, []);
});

test('fenced forbidden commands fail; prose mentions do not', () => {
  const root = makeRoot();
  writePlan(root, validPlan());
  writeBoard(root);
  writeReport(
    root,
    'lane-filter',
    '我没有跑 `cargo test --workspace`，只跑了单 crate。\n\n```bash\n$ cargo test -p ferrobase-filter\n$ cargo test --workspace\n```\n\n进度 [T1/2 · 100%] 项:4/4 文件:1 验证:失败(cargo test --workspace) 阻塞:无\n',
  );
  writeReport(root, 'lane-auth');
  const { errors } = verifyBoard({ root, slug: 'demo' });
  assert.equal(errors.length, 1, errors.join('\n'));
  assert.match(errors[0], /cargo test --workspace/);
});

test('brief renders every field the subagent must honour', () => {
  const plan = validPlan();
  const text = renderBrief(plan, plan.lanes[0], { slug: 'demo' });
  for (const expected of ['crates/ferrobase-filter/**', 'cargo test -p ferrobase-filter', '.scratch/demo/agents/lane-filter.md', '## 目标', '## 禁止', '## 回报']) {
    assert.ok(text.includes(expected), `brief missing ${expected}`);
  }
});

test('CLI returns 0 for a valid plan and 1 for a colliding one', () => {
  const root = makeRoot();
  writePlan(root, validPlan());
  assert.equal(main(['check', 'demo'], { root }), 0);

  const plan = validPlan();
  plan.lanes[1].boundary = ['crates/ferrobase-filter/**'];
  writePlan(root, plan);
  assert.equal(main(['check', 'demo'], { root }), 1);
  assert.equal(main(['nope', 'demo'], { root }), 2);
});
test('covers() matches exact files and descendants, not sibling prefixes', () => {
  assert.equal(covers('crates/a/**', 'crates/a/src/x.rs'), true);
  assert.equal(covers('crates/a/src/x.rs', 'crates/a/src/x.rs'), true);
  assert.equal(covers('crates/a/src/x.rs', 'crates/a/src/y.rs'), false);
  assert.equal(covers('crates/ab/**', 'crates/abc/x.rs'), false);
});

test('the root manifests and the progress board are never lane paths', () => {
  const root = makeRoot();
  for (const boundary of ['Cargo.toml', 'Cargo.lock', '.scratch/demo/progress.md']) {
    const plan = validPlan();
    plan.lanes[0].boundary = [boundary];
    const errors = validatePlan(plan, { root, slug: 'demo' }).errors.join('\n');
    assert.match(errors, /not a lane path/, boundary);
  }
});

test('report file name must equal the owner', () => {
  const root = makeRoot();
  const plan = validPlan();
  plan.lanes[0].report = '.scratch/demo/agents/other-name.md';
  const errors = validatePlan(plan, { root, slug: 'demo' }).errors.join('\n');
  assert.match(errors, /must be named "lane-filter\.md"/);
});

test('plan.parent must not overlap a lane', () => {
  const root = makeRoot();
  const plan = validPlan();
  plan.parent = ['crates/ferrobase-filter/src/lib.rs'];
  const errors = validatePlan(plan, { root, slug: 'demo' }).errors.join('\n');
  assert.match(errors, /overlaps lane 01 \(lane-filter\)/);
});

test('a board without a Wave line is a missing decision', () => {
  const root = makeRoot();
  writePlan(root, validPlan());
  writeBoard(
    root,
    BOARD.replace('- Wave: wave/1 (lane-filter, lane-auth)\n', '').replace(
      '- Fan-out: items=2, disjoint=yes, decision=wave/1\n',
      '',
    ),
  );
  writeReport(root, 'lane-filter');
  writeReport(root, 'lane-auth');
  const { errors } = verifyBoard({ root, slug: 'demo' });
  assert.ok(errors.some((error) => /§2\.1 decision missing/.test(error)), errors.join('\n'));
});

test('every ticket file must have a board row', () => {
  const root = makeRoot();
  writePlan(root, validPlan());
  writeBoard(root);
  writeReport(root, 'lane-filter');
  writeReport(root, 'lane-auth');
  fs.mkdirSync(path.join(root, '.scratch/demo/issues'), { recursive: true });
  fs.writeFileSync(path.join(root, '.scratch/demo/issues/07-extra.md'), '# 07 — extra\n');
  const { errors } = verifyBoard({ root, slug: 'demo' });
  assert.ok(errors.some((error) => /ticket 07 \(07-extra\.md\) has no row/.test(error)), errors.join('\n'));
});

test('verified is a lie while rows or gate items are open', () => {
  const root = makeRoot();
  writePlan(root, validPlan());
  const board = BOARD.replace(
    '| 02 | auth | lane-auth | `crates/ferrobase-auth/**` | done | cargo test -p ferrobase-auth 绿 |',
    '| 02 | auth | lane-auth | `crates/ferrobase-auth/**` | doing | — |',
  ).concat('\n## Verification gate\n- [ ] cargo test --workspace\n\n## Verdict\n**verified**\n');
  writeBoard(root, board);
  writeReport(root, 'lane-filter');
  writeReport(root, 'lane-auth');
  const { errors } = verifyBoard({ root, slug: 'demo' });
  assert.ok(errors.some((error) => /verdict is verified but ticket 02 is "doing"/.test(error)), errors.join('\n'));
  assert.ok(errors.some((error) => /gate item is unchecked/.test(error)), errors.join('\n'));
});

test('an empty report means the lane produced nothing', () => {
  const root = makeRoot();
  writePlan(root, validPlan());
  writeBoard(root);
  writeReport(root, 'lane-filter', '');
  writeReport(root, 'lane-auth');
  const { errors } = verifyBoard({ root, slug: 'demo' });
  assert.ok(errors.some((error) => /empty report/.test(error)), errors.join('\n'));
});

test('audit attributes writes to lanes and parent, and fails on escapes', () => {
  const root = makeRoot();
  execFileSync('git', ['init', '-q'], { cwd: root });
  writePlan(root, validPlan());
  fs.writeFileSync(path.join(root, 'crates/ferrobase-filter/src/lib.rs'), 'old');
  fs.writeFileSync(path.join(root, 'crates/ferrobase-auth/src/lib.rs'), 'old');
  assert.equal(snapshot({ root, slug: 'demo' }).entries.length > 0, true);

  fs.writeFileSync(path.join(root, 'crates/ferrobase-filter/src/lib.rs'), 'new');
  fs.writeFileSync(path.join(root, 'NOTES.md'), 'escaped');

  const escaped = audit({ root, slug: 'demo' });
  assert.ok(escaped.errors.some((error) => /NOTES\.md: unattributed write/.test(error)), escaped.errors.join('\n'));
  assert.ok(escaped.assignments.some((entry) => entry.owner === 'lane-filter'));

  const declared = validPlan();
  declared.parent = ['notes.md'];
  fs.renameSync(path.join(root, 'NOTES.md'), path.join(root, 'notes.md'));
  fs.writeFileSync(path.join(root, '.scratch/demo/wave-plan.json'), JSON.stringify(declared, null, 2));
  const attributed = audit({ root, slug: 'demo' });
  assert.deepEqual(attributed.errors, []);
  assert.ok(attributed.assignments.some((entry) => entry.owner === 'parent' && entry.path === 'notes.md'));
});

test('audit refuses to run without a snapshot', () => {
  const root = makeRoot();
  writePlan(root, validPlan());
  const { errors } = audit({ root, slug: 'demo' });
  assert.ok(errors.some((error) => /snapshot/.test(error)), errors.join('\n'));
});

test('an integration-gate command is not a lane command', () => {
  const root = makeRoot();
  for (const command of ['cargo test --workspace', 'cargo fmt --all', 'npm run compat:oracle']) {
    const plan = validPlan();
    plan.lanes[0].command = command;
    const errors = validatePlan(plan, { root, slug: 'demo' }).errors.join('\n');
    assert.match(errors, /belongs to the integration gate/, command);
  }
});

test('audit survives paths with spaces', () => {
  const root = makeRoot();
  execFileSync('git', ['init', '-q'], { cwd: root });
  writePlan(root, validPlan());
  fs.mkdirSync(path.join(root, 'docs'), { recursive: true });
  fs.writeFileSync(path.join(root, 'docs/notes with space.md'), 'old');
  snapshot({ root, slug: 'demo' });
  fs.writeFileSync(path.join(root, 'docs/notes with space.md'), 'new');

  const unattributed = audit({ root, slug: 'demo' });
  assert.ok(
    unattributed.errors.some((error) => /docs\/notes with space\.md: unattributed write/.test(error)),
    unattributed.errors.join('\n'),
  );

  const plan = validPlan();
  plan.parent = ['docs/**'];
  fs.writeFileSync(path.join(root, '.scratch/demo/wave-plan.json'), JSON.stringify(plan, null, 2));
  const attributed = audit({ root, slug: 'demo' });
  assert.deepEqual(attributed.errors, []);
  assert.ok(attributed.assignments.some((entry) => entry.path === 'docs/notes with space.md' && entry.owner === 'parent'));
});

test('three or more serial tickets need a written reason', () => {
  const root = makeRoot();
  const board = [
    '# demo — progress',
    '- Wave: serial',
    '- Fan-out: items=3, disjoint=no, decision=serial',
    '',
    '| # | Ticket | Owner | File boundary | Status | Evidence |',
    '|---|--------|-------|---------------|--------|----------|',
    '| 01 | a | parent | crates/ferrobase-filter/src/a.rs | done | ok |',
    '| 02 | b | parent | crates/ferrobase-auth/src/b.rs | done | ok |',
    '| 03 | c | parent | crates/ferrobase-filter/src/c.rs | done | ok |',
    '',
  ].join('\n');
  writeBoard(root, board);
  const missing = verifyBoard({ root, slug: 'demo' });
  assert.ok(missing.errors.some((error) => /declared serial with no reason/.test(error)), missing.errors.join('\n'));

  writeBoard(root, board.replace('- Wave: serial', '- Wave: serial — 三个文件同属一个测试二进制，拆开会互相阻塞'));
  const withReason = verifyBoard({ root, slug: 'demo' });
  assert.deepEqual(withReason.errors, []);
});

test('a deletion that predates the snapshot is not this task\'s write', () => {
  const root = makeRoot();
  execFileSync('git', ['init', '-q'], { cwd: root });
  writePlan(root, validPlan());
  fs.writeFileSync(path.join(root, 'old.txt'), 'x');
  execFileSync('git', ['add', 'old.txt'], { cwd: root });
  execFileSync('git', ['-c', 'user.email=t@t', '-c', 'user.name=t', 'commit', '-qm', 'base'], { cwd: root });
  fs.rmSync(path.join(root, 'old.txt'));
  snapshot({ root, slug: 'demo' });
  const { errors } = audit({ root, slug: 'demo' });
  assert.deepEqual(errors, []);
});

test('audit skips a serial task instead of demanding a wave plan', () => {
  const root = makeRoot();
  fs.writeFileSync(
    path.join(root, '.scratch/demo/progress.md'),
    ['# demo — progress', '- Wave: serial — 1 张票', '', '| # | Ticket | Owner | File boundary | Status | Evidence |',
      '|---|--------|-------|---------------|--------|----------|',
      '| 01 | a | parent | crates/ferrobase-filter/src/a.rs | done | ok |', ''].join('\n'),
  );
  const result = audit({ root, slug: 'demo' });
  assert.deepEqual(result.errors, []);
  assert.match(result.skipped, /serial task/);
});

test('a declared external path is attributed and warned, not waived silently', () => {
  const root = makeRoot();
  execFileSync('git', ['init', '-q'], { cwd: root });
  writePlan(root, validPlan());
  fs.mkdirSync(path.join(root, 'crates/other/src'), { recursive: true });
  fs.writeFileSync(path.join(root, 'crates/other/src/lib.rs'), 'old');
  snapshot({ root, slug: 'demo' });
  fs.writeFileSync(path.join(root, 'crates/other/src/lib.rs'), 'other session');

  const undeclared = audit({ root, slug: 'demo' });
  assert.ok(undeclared.errors.some((error) => /crates\/other\/src\/lib\.rs: unattributed/.test(error)));

  const plan = validPlan();
  plan.external = ['crates/other/src/lib.rs'];
  plan.externalNote = 'second session (hook_registry install_with)';
  fs.writeFileSync(path.join(root, '.scratch/demo/wave-plan.json'), JSON.stringify(plan, null, 2));
  const declared = audit({ root, slug: 'demo' });
  assert.deepEqual(declared.errors, []);
  assert.ok(declared.assignments.some((entry) => entry.owner === 'external'));
  assert.ok(declared.warnings.some((warning) => /declared external write/.test(warning)));
});

test('external globs are allowed but may not overlap a lane', () => {
  const root = makeRoot();
  const glob = validPlan();
  glob.external = ['crates/other/**'];
  glob.externalNote = 'another session';
  assert.deepEqual(validatePlan(glob, { root, slug: 'demo' }).errors, []);

  const inside = validPlan();
  inside.external = ['crates/ferrobase-filter/**'];
  inside.externalNote = 'another session';
  assert.ok(validatePlan(inside, { root, slug: 'demo' }).errors.some((error) => /overlaps lane 01/.test(error)));
});

test('a second snapshot refuses to launder the writes made since the first', () => {
  const root = makeRoot();
  execFileSync('git', ['init', '-q'], { cwd: root });
  writePlan(root, validPlan());
  assert.equal(snapshot({ root, slug: 'demo' }).error, undefined);
  fs.writeFileSync(path.join(root, 'NOTES.md'), 'made after the first snapshot');
  const second = snapshot({ root, slug: 'demo' });
  assert.match(second.error, /already exists/);
  assert.equal(audit({ root, slug: 'demo' }).errors.length, 1);
  assert.equal(snapshot({ root, slug: 'demo', force: true }).error, undefined);
  assert.deepEqual(audit({ root, slug: 'demo' }).errors, []);
});

test('serial is refused when two ready tickets have disjoint boundaries', () => {
  const root = makeRoot();
  fs.mkdirSync(path.join(root, '.scratch/demo/issues'), { recursive: true });
  const ticket = (id, boundary) =>
    [
      `# ${id} — work`,
      '',
      '**Blocked by:** None — can start immediately',
      '',
      `**File boundary:** ${boundary}`,
      '',
      '**Status:** ready-for-agent',
      '',
    ].join('\n');
  fs.writeFileSync(path.join(root, '.scratch/demo/issues/01-alpha.md'), ticket('01', 'crates/a/src/**'));
  fs.writeFileSync(path.join(root, '.scratch/demo/issues/02-beta.md'), ticket('02', 'crates/b/src/**'));
  fs.writeFileSync(
    path.join(root, '.scratch/demo/progress.md'),
    [
      '# demo — progress',
      '- Wave: serial — one at a time felt safer',
      '',
      '| # | Ticket | Owner | File boundary | Status | Evidence |',
      '|---|--------|-------|---------------|--------|----------|',
      '| 01 | alpha | parent | crates/a/src/** | done | ok |',
      '| 02 | beta | parent | crates/b/src/** | done | ok |',
      '',
    ].join('\n'),
  );

  const result = verifyBoard({ root, slug: 'demo' });
  assert.ok(result.errors.some((error) => /ready \(Blocked by: None\)/.test(error)), result.errors.join('\n'));

  fs.writeFileSync(path.join(root, '.scratch/demo/issues/02-beta.md'), ticket('02', 'crates/a/src/beta.rs'));
  const overlapping = verifyBoard({ root, slug: 'demo' });
  assert.ok(!overlapping.errors.some((error) => /ready \(Blocked by: None\)/.test(error)));
});

test('a serial board may not keep a wave plan around', () => {
  const root = makeRoot();
  writePlan(root, validPlan());
  fs.writeFileSync(
    path.join(root, '.scratch/demo/progress.md'),
    ['# demo — progress', '- Wave: serial — fallback after two lanes collided', '', '| # | Ticket | Owner | File boundary | Status | Evidence |',
      '|---|--------|-------|---------------|--------|----------|',
      '| 01 | a | parent | crates/ferrobase-filter/src/a.rs | done | ok |',
      '| 02 | b | parent | crates/ferrobase-filters/src/b.rs | done | ok |', ''].join('\n'),
  );
  const result = verifyBoard({ root, slug: 'demo' });
  assert.ok(result.errors.some((error) => /declares serial but .*wave-plan\.json exists/.test(error)));
});

test('a lane may not claim the parent-only board even through a prefix', () => {
  const root = makeRoot();
  const plan = validPlan();
  plan.lanes[0].boundary = ['.scratch/demo/**'];
  const { errors } = validatePlan(plan, { root, slug: 'demo' });
  assert.ok(errors.some((error) => /progress\.md is parent-only/.test(error)), errors.join('\n'));
});

test('a lane without an explicit report still gets the default path in its brief', () => {
  const root = makeRoot();
  const plan = validPlan();
  delete plan.lanes[0].report;
  const { errors, lanes } = validatePlan(plan, { root, slug: 'demo' });
  assert.deepEqual(errors, []);
  assert.equal(lanes[0].report, '.scratch/demo/agents/lane-filter.md');
});

test('board rows must agree with the plan on owner', () => {
  const root = makeRoot();
  writePlan(root, validPlan());
  fs.writeFileSync(
    path.join(root, '.scratch/demo/progress.md'),
    ['# demo — progress', '- Wave: wave/1 (lane-filter, lane-api)', '', '| # | Ticket | Owner | File boundary | Status | Evidence |',
      '|---|--------|-------|---------------|--------|----------|',
      '| 01 | a | someone-else | crates/ferrobase-filter/src/a.rs | done | ok |',
      '| 02 | b | lane-api | crates/ferrobase-api/src/b.rs | done | ok |', ''].join('\n'),
  );
  const result = verifyBoard({ root, slug: 'demo' });
  assert.ok(result.errors.some((error) => /owner "someone-else" ≠ plan/.test(error)), result.errors.join('\n'));
});

test('every board owes a Fan-out triage line', () => {
  const root = makeRoot();
  writePlan(root, validPlan());
  writeBoard(root, BOARD.replace('- Fan-out: items=2, disjoint=yes, decision=wave/1\n', ''));
  writeReport(root, 'lane-filter');
  writeReport(root, 'lane-auth');
  const { errors } = verifyBoard({ root, slug: 'demo' });
  assert.ok(errors.some((error) => /every task must triage parallelizability/.test(error)), errors.join('\n'));

  const contradictory = verifyBoard({
    root,
    slug: 'demo',
  });
  void contradictory;
});

test('the triage line must agree with the Wave line and with disjointness', () => {
  const root = makeRoot();
  writePlan(root, validPlan());
  writeReport(root, 'lane-filter');
  writeReport(root, 'lane-auth');

  writeBoard(root, BOARD.replace('- Fan-out: items=2, disjoint=yes, decision=wave/1', '- Fan-out: items=2, disjoint=yes, decision=serial'));
  assert.ok(verifyBoard({ root, slug: 'demo' }).errors.some((error) => /contradicts/.test(error)));

  writeBoard(
    root,
    BOARD.replace('- Wave: wave/1 (lane-filter, lane-auth)', '- Wave: serial').replace(
      '- Fan-out: items=2, disjoint=yes, decision=wave/1',
      '- Fan-out: items=2, disjoint=yes, decision=serial',
    ),
  );
  assert.ok(
    verifyBoard({ root, slug: 'demo' }).errors.some((error) => /disjoint items must fan out|contradicts/.test(error)),
    verifyBoard({ root, slug: 'demo' }).errors.join('\n'),
  );

  writeBoard(root, BOARD.replace('- Fan-out: items=2, disjoint=yes, decision=wave/1', '- Fan-out: items=2, disjoint=no, decision=wave/1'));
  assert.ok(verifyBoard({ root, slug: 'demo' }).errors.some((error) => /disjoint=no/.test(error)) === false);
});

test('ticket readiness overrides a self-declared "not disjoint"', () => {
  const root = makeRoot();
  fs.mkdirSync(path.join(root, '.scratch/demo/issues'), { recursive: true });
  const ticket = (id, boundary) =>
    [`# ${id}`, '', '**Blocked by:** None', '', `**File boundary:** ${boundary}`, '', '**Status:** ready-for-agent', ''].join('\n');
  fs.writeFileSync(path.join(root, '.scratch/demo/issues/01-a.md'), ticket('01', 'crates/a/src/**'));
  fs.writeFileSync(path.join(root, '.scratch/demo/issues/02-b.md'), ticket('02', 'crates/b/src/**'));
  writeBoard(
    root,
    ['# demo — progress', '- Wave: serial — looked coupled to me', '- Fan-out: items=2, disjoint=no, decision=serial', '',
      '| # | Ticket | Owner | File boundary | Status | Evidence |',
      '|---|--------|-------|---------------|--------|----------|',
      '| 01 | a | parent | crates/a/src/** | done | ok |',
      '| 02 | b | parent | crates/b/src/** | done | ok |', ''].join('\n'),
  );
  const { errors } = verifyBoard({ root, slug: 'demo' });
  assert.ok(errors.some((error) => /disjoint per their files, but Fan-out says disjoint=no/.test(error)), errors.join('\n'));
});

test('fanout reports the largest disjoint group', () => {
  const root = makeRoot();
  fs.mkdirSync(path.join(root, '.scratch/demo/issues'), { recursive: true });
  const ticket = (id, boundary, blocked = 'None') =>
    [`# ${id}`, '', `**Blocked by:** ${blocked}`, '', `**File boundary:** ${boundary}`, ''].join('\n');
  fs.writeFileSync(path.join(root, '.scratch/demo/issues/01-a.md'), ticket('01', 'crates/a/src/**'));
  fs.writeFileSync(path.join(root, '.scratch/demo/issues/02-b.md'), ticket('02', 'crates/b/src/**'));
  fs.writeFileSync(path.join(root, '.scratch/demo/issues/03-c.md'), ticket('03', 'crates/a/src/c.rs'));
  fs.writeFileSync(path.join(root, '.scratch/demo/issues/04-d.md'), ticket('04', 'crates/d/src/**', '01'));
  const result = fanout({ root, slug: 'demo' });
  assert.equal(result.total, 4);
  assert.equal(result.ready, 3);
  assert.deepEqual(result.group.map((entry) => entry.id), ['01', '02']);
});

test('a lane report may not paste gate commands', () => {
  const root = makeRoot();
  writePlan(root, validPlan());
  writeBoard(root);
  writeReport(
    root,
    'lane-filter',
    '```bash\n$ npm run agents:check -- demo\n```\n\n进度 [T1/2 · 100%] 项:1/1 文件:1 验证:通过 阻塞:无\n',
  );
  writeReport(root, 'lane-auth');
  const { errors } = verifyBoard({ root, slug: 'demo' });
  assert.ok(errors.some((error) => /agents:check/.test(error)), errors.join('\n'));
});

test('fanout falls back to board rows when there are no issue files', () => {
  const root = makeRoot();
  writeBoard(root, BOARD);
  const result = fanout({ root, slug: 'demo' });
  assert.equal(result.source, 'board');
  assert.equal(result.total, 2);
  assert.deepEqual(result.group.map((entry) => entry.id), ['01', '02']);
});
