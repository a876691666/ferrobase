import assert from 'node:assert/strict';
import { execFileSync } from 'node:child_process';
import path from 'node:path';
import test from 'node:test';
import { fileURLToPath } from 'node:url';

import { CLAUSE, checkObjective, objectiveFor } from './goal.mjs';

const HERE = path.dirname(fileURLToPath(import.meta.url));
const CLI = path.join(HERE, 'goal.mjs');

test('the template carries the clause, the sections and the slug path', () => {
  const objective = objectiveFor('demo', '把并行引导落成硬规则');
  assert.ok(objective.includes('把并行引导落成硬规则'));
  assert.ok(objective.includes(CLAUSE));
  assert.ok(objective.includes('.scratch/demo/progress.md'));
  assert.deepEqual(checkObjective('demo', objective), []);
});

test('check rejects a goal that forgot the clause or names another slug', () => {
  assert.ok(checkObjective('demo', '做完了').some((problem) => /missing/.test(problem)));
  const other = objectiveFor('other', 'x');
  assert.ok(checkObjective('demo', other).some((problem) => /\.scratch\/demo\/progress\.md/.test(problem)));
});

test('the template refuses an empty request or a bad slug', () => {
  assert.throws(() => objectiveFor('demo', '   '));
  assert.throws(() => objectiveFor('Demo Slug', 'x'));
});

test('the CLI is the enforcement point: check exits 1 for a non-compliant goal', () => {
  const slug = 'demo';
  const good = execFileSync(process.execPath, [CLI, 'template', slug, 'request'], { encoding: 'utf8' });
  assert.doesNotThrow(() => execFileSync(process.execPath, [CLI, 'check', slug, good]));
  assert.throws(() => execFileSync(process.execPath, [CLI, 'check', slug, 'just do it'], { stdio: 'pipe' }));
});
