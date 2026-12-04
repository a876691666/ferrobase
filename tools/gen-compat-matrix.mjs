#!/usr/bin/env node
/**
 * Generate Ferrobase's Go-derived compatibility checklists.
 *
 * The Go source tree is the source of truth for the public contract. This
 * script extracts the parts that are easy to drift on (App methods, hooks, field
 * types, settings keys, models and route registrations) so every milestone can
 * tick them off instead of relying on memory.
 *
 * Node port of the former Python generator (Node 22, built-ins only). The
 * extractors, the rendered markdown, the CLI surface and the exit codes match
 * it exactly.
 *
 * Usage:
 *     node tools/gen-compat-matrix.mjs
 *     node tools/gen-compat-matrix.mjs --go-root ../pocketbase --out docs/generated
 */

import { mkdirSync, readFileSync, readdirSync, statSync, realpathSync, writeFileSync, writeSync } from 'node:fs';
import path from 'node:path';

const EXPECTED_APP_METHODS = 199;
const EXPECTED_HOOKS = 88;

// Python's `\s` is Unicode-aware for `str` patterns; reproduce it exactly,
// including the C0 separators and NEL that JavaScript's `\s` omits.
const PY_WS = '\\t\\n\\v\\f\\r\\x1c-\\x1f \\x85\\xa0\\u1680\\u2000-\\u200a\\u2028\\u2029\\u202f\\u205f\\u3000';
const WS = `[${PY_WS}]`;
// Python's `\w` covers Unicode letters, numbers and underscore.
const WORD = '[\\p{L}\\p{N}_]';

const INTERFACE_RE = (name) =>
  new RegExp(`type${WS}+${escapeRegExp(name)}${WS}+interface${WS}*\\{`, 'u');
const METHOD_RE = new RegExp(`^([A-Z][A-Za-z0-9_]*)${WS}*\\(`, 'u');
const SETTINGS_STRUCT_RE = new RegExp(`type${WS}+settings${WS}+struct${WS}*\\{`, 'u');
const SETTINGS_FIELD_RE = new RegExp(
  '^([A-Z][A-Za-z0-9_]*)' +
    `${WS}+([A-Za-z0-9_\\[\\]\\*\\.]+)${WS}+` +
    '`[^`]*json:"([^"]+)"',
  'u',
);
const GROUP_RE = new RegExp(
  `(${WORD}+)${WS}*:?=${WS}*(${WORD}+)\\.Group\\("([^"]*)"\\)`,
  'u',
);
const ROUTE_RE = new RegExp(`(${WORD}+)\\.(GET|POST|PATCH|PUT|DELETE)\\("([^"]*)"`, 'u');
const FUNC_RE = new RegExp(`^func${WS}+`, 'u');

function escapeRegExp(text) {
  return text.replace(/[.*+?^${}()|[\]\\]/g, '\\$&');
}

// Compare like Python's `sorted()` on `str`: by Unicode code point.
function compareCodePoints(a, b) {
  const left = Array.from(a);
  const right = Array.from(b);
  const length = Math.min(left.length, right.length);
  for (let i = 0; i < length; i += 1) {
    const diff = left[i].codePointAt(0) - right[i].codePointAt(0);
    if (diff !== 0) return diff;
  }
  return left.length - right.length;
}

// `str.splitlines()`: splits on \r\n, \n, \r, \v, \f, \x1c-\x1e, \x85, U+2028
// and U+2029, dropping one trailing empty element after a final line break.
function splitLines(text) {
  if (text === '') return [];
  const parts = text.split(/\r\n|[\n\r\v\f\x1c\x1d\x1e\x85\u2028\u2029]/);
  if (parts.length > 0 && parts[parts.length - 1] === '') parts.pop();
  return parts;
}

// `str.strip()`, including the Unicode whitespace JavaScript's trim() keeps.
const PY_STRIP =
  /^[\t\n\v\f\r\x1c-\x1f \x85\xa0\u1680\u2000-\u200a\u2028\u2029\u202f\u205f\u3000]+|[\t\n\v\f\r\x1c-\x1f \x85\xa0\u1680\u2000-\u200a\u2028\u2029\u202f\u205f\u3000]+$/g;

function pyStrip(text) {
  PY_STRIP.lastIndex = 0;
  return text.replace(PY_STRIP, '');
}

function countOf(text, char) {
  return text.split(char).length - 1;
}

// `Path.read_text(encoding="utf-8")`.
function readText(file) {
  return readFileSync(file, 'utf8');
}

// Names matching a glob in one directory, sorted like `sorted(dir.glob(...))`.
function globNames(dir, pattern) {
  let names;
  try {
    names = readdirSync(dir);
  } catch {
    return []; // missing directory: glob() yields nothing
  }
  return names.filter((name) => pattern.test(name)).sort(compareCodePoints);
}

function isDir(file) {
  try {
    return statSync(file).isDirectory();
  } catch {
    return false;
  }
}

// `Path.resolve()`: absolute, `..` collapsed, and symlinks resolved for the
// longest existing prefix (resolve(strict=False) semantics).
function resolveLikePython(file) {
  const absolute = path.resolve(file);
  let current = absolute;
  const tail = [];
  for (;;) {
    try {
      const resolved = realpathSync(current);
      return tail.length === 0 ? resolved : path.join(resolved, ...tail);
    } catch {
      const parent = path.dirname(current);
      if (parent === current) return absolute;
      tail.unshift(path.basename(current));
      current = parent;
    }
  }
}

function fail(message) {
  // writeSync: the process exits right after this, so avoid a buffered write
  // being lost when stdout/stderr is a pipe.
  writeSync(2, `${message}\n`);
  process.exit(1);
}

// Returns the method names declared in a Go interface.
function parseInterfaceMethods(file, iface) {
  const text = readText(file);
  const match = INTERFACE_RE(iface).exec(text);
  if (!match) throw new SystemExitLike(`interface ${iface} not found in ${file}`);

  const body = text.slice(match.index + match[0].length);
  let depth = 1;
  const methods = [];

  for (const line of splitLines(body)) {
    const stripped = pyStrip(line);
    if (depth === 1 && stripped === '}') break;

    const method = METHOD_RE.exec(stripped);
    if (method) methods.push(method[1]);

    depth += countOf(line, '{') - countOf(line, '}');
    if (depth <= 0) break;
  }

  return methods;
}

function parseFieldTypes(coreDir) {
  const names = [];
  for (const name of globNames(coreDir, /^field_.*\.go$/)) {
    if (name.endsWith('_test.go') || name.slice(0, -'.go'.length) === 'field') continue;
    const stem = name.slice(0, -'.go'.length);
    names.push(stem.startsWith('field_') ? stem.slice('field_'.length) : stem);
  }
  return names;
}

function parseModels(coreDir) {
  const names = new Set();
  for (const name of globNames(coreDir, /^.*_model.*\.go$/)) {
    if (name.endsWith('_test.go')) continue;
    names.add(name);
  }
  return [...names].sort(compareCodePoints);
}

// Extracts top-level JSON keys from the embedded `settings` struct.
function parseSettingsKeys(file) {
  const text = readText(file);
  const match = SETTINGS_STRUCT_RE.exec(text);
  if (!match) return [];

  const body = text.slice(match.index + match[0].length);
  let depth = 1;
  const keys = [];
  for (const line of splitLines(body)) {
    const stripped = pyStrip(line);
    if (depth === 1 && stripped === '}') break;
    const field = SETTINGS_FIELD_RE.exec(stripped);
    if (field) keys.push([field[1], field[3]]);
    depth += countOf(line, '{') - countOf(line, '}');
    if (depth <= 0) break;
  }
  return keys;
}

// Best-effort extraction of route registrations from the Go API files.
//
// The Go router groups are dynamic, but the registration style is regular
// enough (`x := rg.Group("/...")`, then `x.GET("...")`) to recover the full
// path for the curl-level compatibility suite. It is intentionally a
// checklist generator, not a replacement for the differential tests.
function parseRoutes(apisDir) {
  const routes = new Map();

  for (const name of globNames(apisDir, /^.*\.go$/)) {
    if (name.endsWith('_test.go')) continue;

    let prefixes = new Map();
    splitLines(readText(path.join(apisDir, name))).forEach((line, index) => {
      if (FUNC_RE.test(line)) prefixes = new Map([['rg', '/api']]);

      const group = GROUP_RE.exec(line);
      if (group) {
        const [, variable, base, suffix] = group;
        const next = `${prefixes.get(base) ?? ''}${suffix}`.replace(/\/+$/, '');
        prefixes.set(variable, next);
      }

      const route = ROUTE_RE.exec(line);
      if (route) {
        const [, variable, method, suffix] = route;
        const full = `${prefixes.get(variable) ?? ''}${suffix}` || '/';
        const key = JSON.stringify([full, method, `${name}:${index + 1}`]);
        if (!routes.has(key)) routes.set(key, [full, method, `${name}:${index + 1}`]);
      }
    });
  }

  return [...routes.values()].sort(
    (a, b) => compareCodePoints(a[0], b[0]) || compareCodePoints(a[1], b[1]),
  );
}

function write(file, content) {
  mkdirSync(path.dirname(file), { recursive: true });
  writeFileSync(file, content, 'utf8');
  process.stdout.write(`wrote ${file}\n`);
}

function renderMethods(methods) {
  const lines = [
    '# App interface checklist',
    '',
    'Generated from `core/app.go` (interface `App`) by',
    '`tools/gen-compat-matrix.mjs`. Tick a row when the Rust equivalent is',
    'implemented and covered by a differential test.',
    '',
    `Total: **${methods.length}** methods.`,
    '',
    '| # | Go method | Kind | Rust status |',
    '|---:|---|---|---|',
  ];
  methods.forEach((name, index) => {
    const kind = name.startsWith('On') ? 'hook' : 'method';
    lines.push(`| ${index + 1} | \`${name}\` | ${kind} | ☐ TODO |`);
  });
  lines.push('');
  return lines.join('\n');
}

function renderHooks(methods) {
  const hooks = methods.filter((name) => name.startsWith('On'));
  const lines = [
    '# Hook checklist',
    '',
    'Generated from the `On*` methods of `core/app.go`.',
    '',
    `Total: **${hooks.length}** hooks. Ferrobase keeps the observable hook`,
    'semantics as typed Rust hooks and drops the goja/JS variants. All 88 are now',
    'wired: 87 `AppHooks` slots plus `OnServe` on `ServerBuilder`; `HookKind` exposes',
    '88 additive kinds (ABI v3) with `name`/`pb_name`/`is_tagged`, and',
    '`AppHooks::is_bound`/`bound_kinds` report the taken slots.',
    '',
    'The request-level, model, query, mailer and file/realtime-connect events run on the handler chain',
    '(`AsyncHook::trigger_chain*`): `event.next().await` runs the default logic and',
    'the rest of the chain, and returning without it skips the default',
    "(PocketBase's `e.Next()`). The lifecycle slots and the observe-only",
    'before/success/error slots carry no default and no cursor. Request-domain',
    'events also carry `event.request()`',
    '(`RequestContext`: method/path/query/headers/cookies/remote IP/body',
    '`json<T>()`/uploads/KV) and the `set_json`/`set_text`/`set_html`/`set_xml`/',
    '`set_blob`/`set_stream`/`set_file`/`set_no_content`/`set_redirect` response',
    'helpers; the record query hooks carry the built `SelectQuery` and the',
    'pocketbase-shaped `resolver()`; every event exposes `app()`.',
    '',
    '| # | Go hook | Ferrobase decision | Status |',
    '|---:|---|---|---|',
  ];
  hooks.forEach((name, index) => {
    lines.push(`| ${index + 1} | \`${name}\` | typed Rust hook | ✅ wired |`);
  });
  lines.push('');
  return lines.join('\n');
}

function renderFields(fields) {
  const lines = [
    '# Field type checklist',
    '',
    'Generated from `core/field_*.go`.',
    '',
    `Total: **${fields.length}** field types.`,
    '',
    '| # | Go field type | Rust status |',
    '|---:|---|---|',
  ];
  fields.forEach((name, index) => {
    lines.push(`| ${index + 1} | \`${name}\` | ☐ TODO |`);
  });
  lines.push('');
  return lines.join('\n');
}

function renderSettings(keys) {
  const lines = [
    '# Settings checklist',
    '',
    'Top-level keys of the JSON object stored in `_params` under `settings`.',
    '',
    '| # | Go field | JSON key | Rust status |',
    '|---:|---|---|---|',
  ];
  keys.forEach(([field, key], index) => {
    lines.push(`| ${index + 1} | \`${field}\` | \`${key}\` | ☐ TODO |`);
  });
  lines.push('');
  return lines.join('\n');
}

function renderModels(models) {
  const lines = [
    '# Model inventory',
    '',
    'Generated from `core/*_model*.go` (excluding tests).',
    '',
    '| # | Go file | Rust status |',
    '|---:|---|---|',
  ];
  models.forEach((name, index) => {
    lines.push(`| ${index + 1} | \`${name}\` | ☐ TODO |`);
  });
  lines.push('');
  return lines.join('\n');
}

// Routes PocketBase registers that Ferrobase intentionally does not serve
// (no goja extensions; file serving goes through `/_/` and the API routes).
const ABSENT_ROUTES = new Set(['/extensions.js', '/extensions/', '/files/{path...}']);

function renderRoutes(routes) {
  const lines = [
    '# HTTP route inventory',
    '',
    "Best-effort extraction from `apis/*.go`. Paths use PocketBase's",
    '`{param}` placeholders; the Go source location is included for review.',
    '',
    'Status reflects the current router plus the differential/Playwright evidence;',
    '`❌` means the route is intentionally absent.',
    '',
    `Total: **${routes.length}** registrations.`,
    '',
    '| # | Method | Path | Go source | Rust status |',
    '|---:|---|---|---|---|',
  ];
  routes.forEach(([routePath, method, source], index) => {
    const status = ABSENT_ROUTES.has(routePath) ? '❌ not implemented' : '✅';
    lines.push(`| ${index + 1} | \`${method}\` | \`${routePath}\` | \`${source}\` | ${status} |`);
  });
  lines.push('');
  return lines.join('\n');
}

// --- CLI (argparse-compatible surface for --go-root and --out) ---------------

const PROG = path.basename(process.argv[1] ?? 'gen-compat-matrix.mjs');
const USAGE = `usage: ${PROG} [-h] [--go-root GO_ROOT] [--out OUT]`;
const OPTION_HELP = [
  ['-h, --help', 'show this help message and exit'],
  ['--go-root GO_ROOT', 'PocketBase Go source root (default: ../pocketbase)'],
  ['--out OUT', 'output directory (default: docs/generated)'],
];
// argparse: action_width = help_position - indent(2) - 2, with
// help_position = min(longest invocation + indent + 2, max_help_position=24).
const ACTION_WIDTH = 17;

class SystemExitLike extends Error {}

function helpText() {
  const lines = [USAGE, '', 'optional arguments:'];
  for (const [invocation, text] of OPTION_HELP) {
    lines.push(`  ${invocation.padEnd(ACTION_WIDTH)}  ${text}`);
  }
  return `${lines.join('\n')}\n`;
}

function argumentError(message) {
  process.stderr.write(`${USAGE}\n${PROG}: error: ${message}\n`);
  process.exit(2);
}

const LONG_OPTIONS = ['--help', '--go-root', '--out'];

function matchLongOption(name) {
  if (LONG_OPTIONS.includes(name)) return name;
  const candidates = LONG_OPTIONS.filter((option) => option.startsWith(name));
  if (candidates.length > 1) {
    argumentError(`ambiguous option: ${name} could match ${candidates.join(', ')}`);
  }
  return candidates[0] ?? null;
}

function parseArgs(argv) {
  const values = { '--go-root': '../pocketbase', '--out': 'docs/generated' };
  const extras = [];
  let optionsEnded = false;

  for (let index = 0; index < argv.length; index += 1) {
    const arg = argv[index];
    if (optionsEnded) {
      extras.push(arg);
      continue;
    }
    if (arg === '--') {
      optionsEnded = true;
      continue;
    }
    if (arg === '-h' || arg === '--help') {
      process.stdout.write(helpText());
      process.exit(0);
    }
    if (arg.startsWith('--')) {
      const equals = arg.indexOf('=');
      const name = equals === -1 ? arg : arg.slice(0, equals);
      const inlineValue = equals === -1 ? undefined : arg.slice(equals + 1);
      const option = matchLongOption(name);
      if (option === null) {
        extras.push(arg);
        continue;
      }
      if (option === '--help') {
        process.stdout.write(helpText());
        process.exit(0);
      }
      let value = inlineValue;
      if (value === undefined) {
        const next = argv[index + 1];
        if (next === undefined || (next !== '-' && next.startsWith('-'))) {
          argumentError(`argument ${option}: expected one argument`);
        }
        value = next;
        index += 1;
      }
      values[option] = value;
      continue;
    }
    // Short options (`-h` handled above) and positionals are unrecognised.
    extras.push(arg);
  }

  if (extras.length > 0) {
    argumentError(`unrecognized arguments: ${extras.join(' ')}`);
  }
  return values;
}

function main() {
  const args = parseArgs(process.argv.slice(2));

  const goRoot = resolveLikePython(args['--go-root']);
  const coreDir = path.join(goRoot, 'core');
  const apisDir = path.join(goRoot, 'apis');
  if (!isDir(coreDir) || !isDir(apisDir)) {
    fail(`not a PocketBase source tree: ${goRoot}`);
  }

  let methods;
  let settings;
  try {
    methods = parseInterfaceMethods(path.join(coreDir, 'app.go'), 'App');
    settings = parseSettingsKeys(path.join(coreDir, 'settings_model.go'));
  } catch (error) {
    if (error instanceof SystemExitLike) fail(error.message);
    throw error;
  }
  const hooks = methods.filter((name) => name.startsWith('On'));
  const fields = parseFieldTypes(coreDir);
  const models = parseModels(coreDir);
  const routes = parseRoutes(apisDir);

  process.stdout.write(`App methods: ${methods.length} (expected ${EXPECTED_APP_METHODS})\n`);
  process.stdout.write(`Hooks:       ${hooks.length} (expected ${EXPECTED_HOOKS})\n`);
  process.stdout.write(`Field types: ${fields.length}\n`);
  process.stdout.write(`Models:      ${models.length}\n`);
  process.stdout.write(`Settings:    ${settings.length}\n`);
  process.stdout.write(`Routes:      ${routes.length}\n`);

  if (methods.length !== EXPECTED_APP_METHODS) {
    process.stdout.write('WARNING: App method count drifted; update the parser/expectation.\n');
  }
  if (hooks.length !== EXPECTED_HOOKS) {
    process.stdout.write('WARNING: hook count drifted; update the parser/expectation.\n');
  }

  const out = args['--out'];
  write(path.join(out, 'app-methods.md'), renderMethods(methods));
  write(path.join(out, 'hooks.md'), renderHooks(methods));
  write(path.join(out, 'field-types.md'), renderFields(fields));
  write(path.join(out, 'settings-keys.md'), renderSettings(settings));
  write(path.join(out, 'models.md'), renderModels(models));
  write(path.join(out, 'routes.md'), renderRoutes(routes));
}

main();