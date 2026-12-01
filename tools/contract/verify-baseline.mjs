#!/usr/bin/env node
/**
 * Freeze and verify the differential compatibility suite baseline.
 *
 * Hashes every file under `tests/compat/cases/` and `tests/compat/golden/`,
 * counts the cases the same way `tests/compat/diff-api.mjs` does, and compares
 * the result with `tests/baselines/compat-537.json`.
 *
 * The 537-case count is a hard invariant: adding/removing a case changes the
 * contract under test and must be a deliberate edit to this script and the
 * baseline file, not something COMPAT_BASELINE_ACCEPT can wave through. That
 * variable only accepts byte drift (for example a reviewed golden recapture).
 *
 * Usage:
 *   node tools/contract/verify-baseline.mjs [--check]
 *   node tools/contract/verify-baseline.mjs --write
 *   COMPAT_BASELINE_ACCEPT=1 node tools/contract/verify-baseline.mjs --check
 *
 * Exit codes:
 *   0  current cases + goldens match the baseline (or were explicitly accepted)
 *   1  drift, missing baseline, malformed cases, or a non-537 case count
 *
 * This script only reads tests/compat; it never modifies it. It uses Node
 * built-ins only (no npm install, no Python).
 */

import crypto from 'node:crypto';
import fs from 'node:fs';
import path from 'node:path';
import process from 'node:process';
import { fileURLToPath } from 'node:url';

const ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '../..');
const CASES_DIR = path.join(ROOT, 'tests/compat/cases');
const GOLDEN_DIR = path.join(ROOT, 'tests/compat/golden');
const BASELINE_PATH = path.join(ROOT, 'tests/baselines/compat-537.json');
const EXPECTED_CASE_COUNT = 537;
const SCHEMA = 1;
const GENERATED_BY = 'tools/contract/verify-baseline.mjs --write';

function usage() {
  return [
    'Usage: node tools/contract/verify-baseline.mjs [--check|--write]',
    '',
    '  --check   compare tests/compat with tests/baselines/compat-537.json (default)',
    '  --write   rewrite the baseline from the current files (requires 537 cases)',
    '  --help    show this help',
    '',
    'Environment:',
    '  COMPAT_BASELINE_ACCEPT=1  accept file/hash drift and rewrite the baseline',
    '                            (a changed case count is never accepted)',
  ].join('\n');
}

function parseMode(argv) {
  let selected = null;
  for (const argument of argv) {
    if (argument === '--check' || argument === '--write') {
      const next = argument.slice(2);
      if (selected !== null && selected !== next) {
        throw new Error('choose either --check or --write, not both');
      }
      selected = next;
    } else if (argument === '--help' || argument === '-h') {
      selected = 'help';
    } else {
      throw new Error(`unknown argument ${JSON.stringify(argument)}\n\n${usage()}`);
    }
  }
  return selected ?? 'check';
}

function isDirectory(target) {
  try {
    return fs.statSync(target).isDirectory();
  } catch {
    return false;
  }
}

/** Lists regular files below `directory`, sorted, ignoring dotfiles. */
function walkFiles(directory) {
  if (!isDirectory(directory)) {
    throw new Error(`directory not found: ${path.relative(ROOT, directory)}`);
  }
  const files = [];
  const entries = fs
    .readdirSync(directory, { withFileTypes: true })
    .sort((left, right) => (left.name < right.name ? -1 : left.name > right.name ? 1 : 0));
  for (const entry of entries) {
    if (entry.name.startsWith('.')) continue;
    const full = path.join(directory, entry.name);
    if (entry.isDirectory()) {
      files.push(...walkFiles(full));
    } else if (entry.isFile()) {
      files.push(full);
    }
  }
  return files;
}

function sha256(file) {
  return crypto.createHash('sha256').update(fs.readFileSync(file)).digest('hex');
}

function relative(file) {
  return path.relative(ROOT, file).split(path.sep).join('/');
}

/** Returns a sorted `{ relativePath: sha256 }` map. */
function hashTree(directory) {
  const hashes = {};
  for (const file of walkFiles(directory)) {
    hashes[relative(file)] = sha256(file);
  }
  return Object.fromEntries(
    Object.entries(hashes).sort(([left], [right]) => (left < right ? -1 : left > right ? 1 : 0)),
  );
}

/** Counts cases exactly like tests/compat/diff-api.mjs's `loadCases`. */
function countCases() {
  const files = fs
    .readdirSync(CASES_DIR)
    .filter((name) => !name.startsWith('.') && name.endsWith('.json'))
    .sort();
  if (files.length === 0) {
    throw new Error(`no *.json case files in ${relative(CASES_DIR)}`);
  }

  let total = 0;
  const seen = new Map();
  for (const name of files) {
    const file = path.join(CASES_DIR, name);
    let data;
    try {
      data = JSON.parse(fs.readFileSync(file, 'utf8'));
    } catch (error) {
      throw new Error(`${relative(file)}: invalid JSON: ${error.message}`);
    }
    const cases = Array.isArray(data) ? data : data?.cases;
    if (!Array.isArray(cases)) {
      throw new Error(`${relative(file)}: expected a JSON array or an object with a 'cases' array`);
    }
    for (const [index, testCase] of cases.entries()) {
      const caseName = testCase?.name;
      if (typeof caseName !== 'string' || caseName === '') {
        throw new Error(`${relative(file)}: case ${index} is missing a non-empty 'name'`);
      }
      if (seen.has(caseName)) {
        throw new Error(
          `duplicate case name ${JSON.stringify(caseName)} in ${seen.get(caseName)} and ${relative(file)}`,
        );
      }
      seen.set(caseName, relative(file));
    }
    total += cases.length;
  }

  return { total, caseFileCount: files.length };
}

function collectCurrent() {
  const cases = hashTree(CASES_DIR);
  const golden = hashTree(GOLDEN_DIR);
  const { total, caseFileCount } = countCases();
  return {
    cases,
    golden,
    caseCount: total,
    caseFileCount,
    goldenFileCount: Object.keys(golden).length,
  };
}

function buildBaseline(current) {
  if (current.caseCount !== EXPECTED_CASE_COUNT) {
    throw new Error(
      `expected exactly ${EXPECTED_CASE_COUNT} compat cases, found ${current.caseCount} in ${current.caseFileCount} file(s). ` +
        'A case-count change is a contract change: update the suite and this baseline deliberately.',
    );
  }
  return {
    schema: SCHEMA,
    generated_by: GENERATED_BY,
    description:
      'Frozen SHA-256 baseline for tests/compat/cases/** and tests/compat/golden/**. ' +
      'Regenerate only after reviewing the compat diff; see tests/baselines/README.md.',
    case_count: current.caseCount,
    case_file_count: current.caseFileCount,
    golden_file_count: current.goldenFileCount,
    total_hashed_files: Object.keys(current.cases).length + Object.keys(current.golden).length,
    cases: current.cases,
    golden: current.golden,
  };
}

function readBaseline() {
  if (!fs.existsSync(BASELINE_PATH)) {
    throw new Error(
      `baseline not found: ${relative(BASELINE_PATH)}\n` +
        'Create it once with: node tools/contract/verify-baseline.mjs --write',
    );
  }
  let baseline;
  try {
    baseline = JSON.parse(fs.readFileSync(BASELINE_PATH, 'utf8'));
  } catch (error) {
    throw new Error(`${relative(BASELINE_PATH)}: invalid JSON: ${error.message}`);
  }
  if (baseline.schema !== SCHEMA) {
    throw new Error(
      `${relative(BASELINE_PATH)}: unsupported schema ${JSON.stringify(baseline.schema)} (expected ${SCHEMA})`,
    );
  }
  if (!baseline.cases || typeof baseline.cases !== 'object') {
    throw new Error(`${relative(BASELINE_PATH)}: missing 'cases' hash map`);
  }
  if (!baseline.golden || typeof baseline.golden !== 'object') {
    throw new Error(`${relative(BASELINE_PATH)}: missing 'golden' hash map`);
  }
  if (baseline.case_count !== EXPECTED_CASE_COUNT) {
    throw new Error(
      `${relative(BASELINE_PATH)}: case_count is ${baseline.case_count}, expected ${EXPECTED_CASE_COUNT}`,
    );
  }
  return baseline;
}

function writeBaseline(baseline) {
  fs.mkdirSync(path.dirname(BASELINE_PATH), { recursive: true });
  const temporary = `${BASELINE_PATH}.tmp`;
  fs.writeFileSync(temporary, `${JSON.stringify(baseline, null, 2)}\n`);
  fs.renameSync(temporary, BASELINE_PATH);
}

function compareTree(kind, current, baseline) {
  const added = [];
  const removed = [];
  const changed = [];
  for (const [file, hash] of Object.entries(current)) {
    const old = baseline[file];
    if (old === undefined) added.push(file);
    else if (old !== hash) changed.push({ file, old, current: hash });
  }
  for (const file of Object.keys(baseline)) {
    if (!(file in current)) removed.push(file);
  }
  return { kind, added, removed, changed };
}

function describeDrift(current, baseline) {
  const sections = [
    compareTree('cases', current.cases, baseline.cases),
    compareTree('golden', current.golden, baseline.golden),
  ];

  const lines = [];
  const drift =
    current.caseCount !== baseline.case_count ||
    current.caseFileCount !== baseline.case_file_count ||
    current.goldenFileCount !== baseline.golden_file_count ||
    sections.some(({ added, removed, changed }) => added.length + removed.length + changed.length > 0);

  if (!drift) return { drift: false, lines };

  lines.push(
    `compat baseline drift: ${current.caseCount} cases / ${current.caseFileCount} case files / ` +
      `${current.goldenFileCount} golden files`,
  );
  lines.push(
    `baseline:             ${baseline.case_count} cases / ${baseline.case_file_count} case files / ` +
      `${baseline.golden_file_count} golden files`,
  );

  for (const section of sections) {
    const total = section.added.length + section.removed.length + section.changed.length;
    if (total === 0) continue;
    lines.push('');
    lines.push(`${section.kind} (${total} changed):`);
    for (const file of section.added) lines.push(`  + ${file}  (new)`);
    for (const file of section.removed) lines.push(`  - ${file}  (deleted)`);
    for (const { file, old, current: hash } of section.changed) {
      lines.push(`  ~ ${file}  ${old.slice(0, 12)} -> ${hash.slice(0, 12)}`);
    }
  }

  lines.push('');
  lines.push(
    'Review the diff (tests/compat/README.md explains the case/golden contract).',
  );
  lines.push(
    'If the drift is intentional, rerun with COMPAT_BASELINE_ACCEPT=1 to rewrite ' +
      relative(BASELINE_PATH) +
      '.',
  );
  return { drift: true, lines };
}

function main() {
  const mode = parseMode(process.argv.slice(2));
  if (mode === 'help') {
    console.log(usage());
    return;
  }

  const current = collectCurrent();
  if (current.caseCount !== EXPECTED_CASE_COUNT) {
    throw new Error(
      `expected exactly ${EXPECTED_CASE_COUNT} compat cases, found ${current.caseCount} in ` +
        `${current.caseFileCount} file(s). Case-count drift is never auto-accepted; update the ` +
        'contract baseline deliberately.',
    );
  }

  if (mode === 'write') {
    const baseline = buildBaseline(current);
    writeBaseline(baseline);
    console.log(
      `wrote ${relative(BASELINE_PATH)}: ${current.caseCount} cases, ` +
        `${current.caseFileCount} case files, ${current.goldenFileCount} golden files, ` +
        `${baseline.total_hashed_files} hashed files`,
    );
    return;
  }

  const baseline = readBaseline();
  const { drift, lines } = describeDrift(current, baseline);
  if (!drift) {
    console.log(
      `compat baseline OK: ${current.caseCount} cases / ${current.caseFileCount} case files / ` +
        `${current.goldenFileCount} golden files (${Object.keys(current.cases).length + Object.keys(current.golden).length} hashed files)`,
    );
    return;
  }

  console.error(lines.join('\n'));
  if (process.env.COMPAT_BASELINE_ACCEPT === '1') {
    const accepted = buildBaseline(current);
    writeBaseline(accepted);
    console.error('');
    console.error(
      `COMPAT_BASELINE_ACCEPT=1: rewrote ${relative(BASELINE_PATH)}; commit the reviewed baseline change.`,
    );
    return;
  }

  console.error('');
  console.error(
    'Refusing to accept drift. Re-run with COMPAT_BASELINE_ACCEPT=1 after reviewing the change.',
  );
  process.exitCode = 1;
}

try {
  main();
} catch (error) {
  console.error(`error: ${error.message}`);
  process.exitCode = 1;
}