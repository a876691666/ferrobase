#!/usr/bin/env node
/**
 * Rebrand the vendored PocketBase dashboard for Ferrobase.
 *
 * The dashboard is a pre-built Vite bundle (no Svelte sources in this repo), so
 * branding is applied as a deterministic rewrite of the shipped HTML/JS strings.
 * Technical compatibility identifiers are rewritten too, except where doing so
 * would silently change persisted state: `pocketbase_auth` becomes
 * `ferrobase_auth` and existing sessions are intentionally not migrated.
 *
 * Run from the repository root after refreshing `crates/ferrobase-ui/assets/ui`
 * from upstream:
 *
 *     node tools/brand-ui.mjs
 *
 * The script is a line-for-line port of the former `scripts/brand-ui.py`:
 * the same ordered rewrite maps, the same UTF-8/LF handling, the same
 * deterministic walk and the same printed summary.
 */

import { readdirSync, readFileSync, statSync, writeFileSync } from 'node:fs';
import path from 'node:path';

const ROOT = path.resolve(import.meta.dirname, '..');
const UI = path.join(ROOT, 'crates/ferrobase-ui/assets/ui');

// The project publishes only a static GitHub Pages site; there is no hosted
// demo and no custom domain. Keep these in sync with docs/branding.md.
const SITE = 'https://a876691666.github.io/ferrobase';
const DOCS = `${SITE}/docs/`;
const RELEASES = 'https://github.com/a876691666/ferrobase/releases';

// Dashboard deep links target the multi-page docs site. Upstream paths and the
// old ferrobase.dev paths are both mapped, so the script is idempotent and can
// also migrate an already-branded bundle. Order matters: more specific paths
// must stay ahead of their prefixes (for example `/js-sdk#auto-cancellation`
// before `/js-sdk`), so these are ordered pairs, not a plain object.
const PATH_MAP = [
  ['/dart-sdk', `${DOCS}#dart-sdk`],
  ['/js-sdk#auto-cancellation', `${DOCS}#auto-cancellation`],
  ['/js-sdk', `${DOCS}#js-sdk`],
  ['/releases', RELEASES],
  ['/docs/api-realtime/', `${SITE}/docs/api-realtime/`],
  ['/docs/api-rules-and-filters', `${SITE}/docs/api-rules-and-filters/`],
  ['/docs/authentication#authenticate-with-oauth2', `${SITE}/docs/authentication/#oauth2`],
  ['/docs/authentication#multi-factor-authentication', `${SITE}/docs/authentication/#mfa`],
  ['/docs/authentication/#oauth2-integration.', `${SITE}/docs/authentication/#oauth2`],
  ['/docs/collections/#fields', `${SITE}/docs/collections/#fields`],
  ['/docs/files-handling#protected-files', `${SITE}/docs/files-handling/#protected`],
  ['/docs/files-handling', `${SITE}/docs/files-handling/`],
  ['/docs/go-jobs-scheduling/', `${SITE}/docs/rust-jobs-scheduling/`],
  ['/docs/go-migrations/', `${SITE}/docs/rust-migrations/`],
  ['/docs/going-to-production/#limit-superusers-to-specific-ipssubnets', `${SITE}/docs/going-to-production/#superusers`],
  ['/docs/js-jobs-scheduling/', `${SITE}/docs/rust-jobs-scheduling/`],
  ['/docs/js-migrations/', `${SITE}/docs/rust-migrations/`],
  ['/docs', DOCS],
];

// Older branded bundles linked every guide to an anchor on the single docs
// page. Remap those anchors to the pages they now live on.
const LEGACY_ANCHORS = [
  [`${DOCS}#collections`, `${SITE}/docs/collections/`],
  [`${DOCS}#files`, `${SITE}/docs/files-handling/`],
  [`${DOCS}#protected-files`, `${SITE}/docs/files-handling/#protected`],
  [`${DOCS}#jobs`, `${SITE}/docs/rust-jobs-scheduling/`],
  [`${DOCS}#limit-superusers`, `${SITE}/docs/going-to-production/#superusers`],
  [`${DOCS}#mfa`, `${SITE}/docs/authentication/#mfa`],
  [`${DOCS}#migrations`, `${SITE}/docs/rust-migrations/`],
  [`${DOCS}#oauth2`, `${SITE}/docs/authentication/#oauth2`],
  [`${DOCS}#realtime`, `${SITE}/docs/api-realtime/`],
  [`${DOCS}#rules`, `${SITE}/docs/api-rules-and-filters/`],
];

// SDK identifiers are exempt from the product rename. The dashboard's code
// samples must import the package users can actually install: the upstream
// `pocketbase` client published on npm and pub.dev. Ferrobase does not publish
// its own `ferrobase` JavaScript/Dart package, so rewriting these identifiers
// would document an import that fails at resolution time. Restore them last, so
// the blind `PocketBase`/`pocketbase` rename above cannot leak into examples and
// this script stays idempotent when run against an already-branded bundle.
const SDK_RESTORE = [
  ["import Ferrobase from 'ferrobase'", "import PocketBase from 'pocketbase'"],
  ['import Ferrobase from "ferrobase"', 'import PocketBase from "pocketbase"'],
  ["require('ferrobase')", "require('pocketbase')"],
  ['require("ferrobase")', 'require("pocketbase")'],
  ['new Ferrobase(', 'new PocketBase('],
  ['final pb = Ferrobase(', 'final pb = PocketBase('],
  ["'package:ferrobase/ferrobase.dart'", "'package:pocketbase/pocketbase.dart'"],
  ['"package:ferrobase/ferrobase.dart"', '"package:pocketbase/pocketbase.dart"'],
  ['npm install ferrobase', 'npm install pocketbase'],
  ['dart pub add ferrobase', 'dart pub add pocketbase'],
];

const REWRITE_SUFFIXES = new Set(['.html', '.js', '.css', '.json', '.svg']);

/**
 * Literal, all-occurrences replacement with the exact semantics of Python's
 * `str.replace` (no `$` pattern expansion, unlike `String.prototype.replace`).
 */
function replaceAll(text, search, replacement) {
  if (search === '') return text;
  return text.split(search).join(replacement);
}

/**
 * Port of `pathlib.Path.read_text(encoding="utf-8")`: UTF-8 decoding plus
 * universal-newline conversion (`\r\n` and lone `\r` become `\n`), which the
 * Python script would persist on write.
 */
function readText(file) {
  return readFileSync(file, 'utf8').replace(/\r\n?/g, '\n');
}

/** Port of `pathlib.PurePath.suffix` (exact Python rule, not `path.extname`). */
function suffixOf(name) {
  const i = name.lastIndexOf('.');
  return i > 0 && i < name.length - 1 ? name.slice(i) : '';
}

/**
 * Deterministic walk of every regular file below `dir`, mirroring
 * `sorted(UI.rglob("*"))` followed by the `is_file()`/suffix filter. Python
 * sorts the full path strings by code point; comparing the UTF-8 bytes gives
 * the same order. Symlinked directories are not descended into (pathlib's
 * `rglob` default), while a symlink to a regular file still counts as a file.
 */
function listRewriteCandidates(dir) {
  const found = [];
  const walk = (current) => {
    for (const entry of readdirSync(current, { withFileTypes: true })) {
      const full = path.join(current, entry.name);
      if (entry.isDirectory()) {
        walk(full);
        continue;
      }
      if (!REWRITE_SUFFIXES.has(suffixOf(entry.name))) continue;
      let stat;
      try {
        stat = statSync(full);
      } catch {
        continue;
      }
      if (stat.isFile()) found.push(full);
    }
  };
  walk(dir);
  return found.sort((a, b) => Buffer.compare(Buffer.from(a, 'utf8'), Buffer.from(b, 'utf8')));
}

function rewriteUrls(text) {
  for (const host of ['https://ferrobase.dev', 'https://pocketbase.io']) {
    for (const [oldPath, newUrl] of PATH_MAP) {
      text = replaceAll(text, host + oldPath, newUrl);
    }
    text = replaceAll(text, host, SITE);
  }
  for (const [oldUrl, newUrl] of LEGACY_ANCHORS) {
    text = replaceAll(text, oldUrl, newUrl);
  }
  return replaceAll(text, 'https://ganigeorgiev.com/pocketbase', SITE);
}

function rewrite(file) {
  const text = readText(file);
  const original = text;
  let next = rewriteUrls(text);
  // Longest/most specific first, before the generic lowercase rename.
  next = replaceAll(next, 'PocketBase', 'Ferrobase');
  next = replaceAll(next, 'pocketbase', 'ferrobase');
  // Applied last: package names must keep resolving from npm/pub.dev.
  for (const [oldName, newName] of SDK_RESTORE) {
    next = replaceAll(next, oldName, newName);
  }
  if (next !== original) {
    writeFileSync(file, next, 'utf8');
    return true;
  }
  return false;
}

function main() {
  let changed = 0;
  for (const file of listRewriteCandidates(UI)) {
    if (rewrite(file)) changed += 1;
  }
  console.log(`rebranded ${changed} file(s) under ${UI}`);
  return 0;
}

process.exitCode = main();