#!/usr/bin/env node
/**
 * Goal objective template + check.
 *
 * A DSH goal outlives the turn that creates it: it is re-read on every
 * continuation round. So the objective is the one place where "follow
 * AGENTS.md" cannot be left to memory — it has to be in the text.
 *
 *   node tools/agents/goal.mjs template <slug> "<request>"
 *   node tools/agents/goal.mjs check <slug> "<objective>"
 *
 * Zero dependencies; exit codes: 0 pass, 1 violation, 2 usage error.
 */

import process from 'node:process';

export const CLAUSE = '必须强制遵守 AGENTS.md';
export const SECTIONS = '§1 gate、§2.1 fanout（能并行必须派 lane）、§3 子代理只干活不碰门禁、§4 每步进度行、§5 parent 统一门禁';

/** The objective text every goal in this repo must carry. */
export function objectiveFor(slug, request) {
  if (!slug || !/^[a-z0-9][a-z0-9-]*$/.test(slug)) {
    throw new Error(`slug "${slug}" must be kebab-case`);
  }
  const ask = String(request ?? '').trim();
  if (ask === '') throw new Error('the request sentence is required');
  return [
    ask,
    '',
    `${CLAUSE}：${SECTIONS}。`,
    `偏离即失败；进度与 verdict 写在 .scratch/${slug}/progress.md。`,
  ].join('\n');
}

/** Return the missing pieces of an objective, [] when it is compliant. */
export function checkObjective(slug, objective) {
  const problems = [];
  const text = String(objective ?? '');
  if (!text.includes(CLAUSE)) problems.push(`missing "${CLAUSE}"`);
  const marker = `.scratch/${slug}/progress.md`;
  if (!text.includes(marker)) problems.push(`missing "${marker}"`);
  return problems;
}

function usage() {
  return [
    'Usage: node tools/agents/goal.mjs <command> <slug> "<text>"',
    '',
    '  template <slug> "<request>"     print the compliant objective for create_goal / update_goal edit',
    '  check    <slug> "<objective>"   exit 1 unless the objective carries the AGENTS.md clause + progress path',
    '',
    'Exit codes: 0 pass, 1 violation, 2 usage error.',
  ].join('\n');
}

function main(argv) {
  const [command, slug, text] = argv;
  if (command === 'template') {
    try {
      console.log(objectiveFor(slug, text));
      return 0;
    } catch (error) {
      console.error(`FAIL ${error.message}`);
      return 2;
    }
  }
  if (command === 'check') {
    const problems = checkObjective(slug, text);
    if (problems.length === 0) {
      console.log(`PASS: goal objective for "${slug}" carries the AGENTS.md clause and its progress path.`);
      return 0;
    }
    console.error(`FAIL: ${problems.join('; ')}`);
    return 1;
  }
  console.error(usage());
  return 2;
}

if (process.argv[1] && process.argv[1].endsWith('goal.mjs')) {
  process.exitCode = main(process.argv.slice(2));
}

export { main };
