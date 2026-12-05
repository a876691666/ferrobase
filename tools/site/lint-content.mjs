#!/usr/bin/env node
// Read-only lint for `website/src/lib/content/*.html`.
//
// Why this exists: every content change used to be verified with
// `npm run site:build`, which writes `.svelte-kit/` and `build/`. Lanes run in
// parallel in one checkout, so two concurrent builds race on those directories
// and fail with ENOENT that has nothing to do with the lane's edit. This script
// only reads, so any number of lanes can run it at once; the build stays where
// it belongs — in the integration gate.
//
// Usage:
//   node tools/site/lint-content.mjs                    # every content page
//   node tools/site/lint-content.mjs api-health.html    # only the named files
//   node tools/site/lint-content.mjs --ids api-records.html   # print heading ids
//
// The corpus-level check (a content `.html` that `pages.json` never names) runs
// on every invocation, including `--ids` and a run that names a subset: a page
// the build does not render is invisible to any per-file check. The per-file
// checks run only on the selected files.
//
// Exit codes: 0 clean or warnings only, 1 problems, 2 usage error.
// A warning never changes the exit code: rule 11 asks a page over 700 lines to
// be evaluated for splitting, not to be split.

import fs from 'node:fs';
import path from 'node:path';

import {
  decodeEntities,
  firstScreen,
  headings,
  lineCount,
  stripComments,
  titleCount,
  versions
} from '../../website/src/lib/toc.js';

const ROOT = process.cwd();
// Overridable so the positive tests can drive this linter over a throwaway
// corpus: a rule that no page currently violates has no way to prove it still
// fires, and a check nobody can prove is a check that silently rots.
const CONTENT = process.env.FERROBASE_CONTENT_DIR
  ? path.resolve(process.env.FERROBASE_CONTENT_DIR)
  : path.join(ROOT, 'website/src/lib/content');
const FIRST_SCREEN_WORDS = 120;
const PARAGRAPH_WORDS = 100;
const MAX_ALERTS = 2;
const QUICK_LINK_ENTRIES = 2;
// `--ids` inventories the whole outline, not only the TOC's levels 2-3.
const ALL_LEVELS = [1, 2, 3, 4, 5, 6];
// Rule 11: a page over this many lines must be *evaluated* for splitting, so
// this is a warning, not a failure. Splitting is a content decision, not
// something a linter can make.
const MAX_PAGE_LINES = 700;
// The only `.html` files under the content directory that are not documented
// pages. `landing` and `not-found` are route-level markup: a Svelte route
// renders each file directly, so there is nothing for `pages.json` to name and
// no article body to lint. Every other `.html` file must be reachable from
// `pages.json`, because that is the only page map the build reads —
// `pages.js` resolves a body by the entry's `name` — so a file nobody names is
// never rendered: a page the site does not have.
const NON_PAGE_FILES = new Set(['landing', 'not-found']);

const argv = process.argv.slice(2);
const idsMode = argv.includes('--ids');
const names = argv.filter((a) => !a.startsWith('--'));

if (!fs.existsSync(CONTENT)) {
  console.error(`no content directory at ${CONTENT}`);
  process.exit(2);
}

// The docs pages are exactly the bodies `pages.json` names; `landing.html` and
// `not-found.html` are route-level markup, not documented pages, and have no
// article body to lint.
const pagesJson = JSON.parse(fs.readFileSync(path.join(CONTENT, 'pages.json'), 'utf8'));
const all = [...new Set(pagesJson.map((page) => `${page.name}.html`))].filter((f) =>
  fs.existsSync(path.join(CONTENT, f))
);
const files = names.length
  ? names.map((n) => (n.endsWith('.html') ? n : `${n}.html`)).filter((n) => {
      if (all.includes(n)) return true;
      console.error(`unknown content file: ${n}`);
      process.exitCode = 2;
      return false;
    })
  : all.sort();

const problems = [];
const warnings = [];
const note = (file, message) => problems.push(`${file}: ${message}`);
const warn = (file, message) => warnings.push(`${file}: ${message}`);

const words = (text) => (text.match(/[A-Za-z]{2,}/g) ?? []).length;
const strip = (html) => html.replace(/<[^>]+>/g, ' ');

// Every `<h2>`-`<h6>` that carries no id is a section a reader can never link
// to — and, because headings() only collects headings that have an id, one that
// silently disappears from both "On this page" and the search index. The
// extractor cannot report them by construction (it drops them at every level),
// so this asks the complement question: it reads tag names, while what a
// heading *means* (label, entities, duplicate ids, level filter) stays in the
// shared extractor. h1 is exempt on purpose: it is the page title, never a TOC
// entry, and every docs page carries one without an id.
const TAG_TOKEN = /<\/?([a-z][a-z0-9]*)\b[^>]*>/gi;
const ANCHOR_HEADING = /^h[2-6]$/;
const HAS_ID = /\sid\s*=\s*["'][^"']+["']/i;

const headingsWithoutId = (body) => {
  const source = stripComments(body);
  const missing = [];
  let open = null;
  for (const match of source.matchAll(TAG_TOKEN)) {
    const name = match[1].toLowerCase();
    if (match[0].startsWith('</')) {
      if (!open || open.name !== name) continue;
      if (open.missing) {
        // Tags vanish rather than becoming spaces: `headings()` strips them with
        // `` too, so a quoted label reads the same in the message and in the TOC.
        const label = decodeEntities(source.slice(open.after, match.index).replace(/<[^>]+>/g, ''))
          .replace(/\s+/g, ' ')
          .trim();
        missing.push({ level: open.level, label });
      }
      open = null;
      continue;
    }
    if (!/^h[1-6]$/.test(name)) continue;
    open = {
      name,
      level: Number(name.slice(1)),
      after: match.index + match[0].length,
      missing: ANCHOR_HEADING.test(name) && !HAS_ID.test(match[0])
    };
  }
  return missing;
};

// Corpus-level, so it is not skipped by `--ids` — but only on a run that names
// no files. A lane that names its own files must not fail on a page outside its
// boundary (AGENTS.md §3); the parent's full run is where this fires.
if (names.length === 0)
for (const file of fs.readdirSync(CONTENT).filter((f) => f.endsWith('.html')).sort()) {
  if (all.includes(file)) continue;
  if (NON_PAGE_FILES.has(file.replace(/\.html$/, ''))) continue;
  note(file, 'not named in pages.json, so the build never renders this page');
}

// Warnings print on every path — clean, failing or `--ids` — and a run with only
// warnings still exits 0.
const report = () => {
  for (const warning of warnings) console.error(`WARN ${warning}`);
  if (!problems.length) return;
  for (const problem of problems) console.error(`FAIL ${problem}`);
  // The dead-page check reports on a file that was not checked, so count the
  // files a problem actually names rather than the files selected.
  const problemFiles = new Set(problems.map((problem) => problem.slice(0, problem.indexOf(':'))));
  console.error(
    `\n${problems.length} problem(s) in ${problemFiles.size} file(s), ${warnings.length} warning(s).`
  );
  process.exit(process.exitCode ?? 1);
};

if (idsMode) {
  for (const file of files) {
    const body = fs.readFileSync(path.join(CONTENT, file), 'utf8');
    const ids = headings(body, ALL_LEVELS).map((h) => `${h.level}:${h.id}`);
    console.log(`${file}\t${ids.length}\t${ids.join(' ')}`);
  }
  report();
  // `--ids` prints a machine-readable inventory; keep stderr quiet in that mode
  // once there is nothing to report.
  process.exit(process.exitCode ?? 0);
}

for (const file of files) {
  const body = fs.readFileSync(path.join(CONTENT, file), 'utf8');

  // Every element id, not just heading ids: `<p id="planned">`, `<div
  // class="table-wrap" id="implemented">` and the landing page's `<section id>`
  // are anchors too. headings() cannot serve this sweep — it drops repeats by
  // contract (the TOC keys on id), so a duplicate check fed from it could never
  // fire. This scan is an id inventory, not another heading extractor.
  // `\s` before `id`, not `\b`: `data-id="x"` is not an id here either, and the
  // id-less-heading check below uses the same rule.
  const ids = [...body.matchAll(/\sid\s*=\s*["']([^"']+)["']/g)].map((m) => m[1]);
  const duplicates = [...new Set(ids.filter((id, index) => ids.indexOf(id) !== index))];
  if (duplicates.length) note(file, `duplicate id ${duplicates.join(', ')}`);

  const idSet = new Set(ids);
  for (const match of body.matchAll(/href="#([^"]+)"/g)) {
    if (!idSet.has(match[1])) note(file, `dangling anchor #${match[1]}`);
  }

  // One title per page. The count comes from the shared extractor's module so
  // this check never grows a heading pattern of its own.
  const titles = titleCount(body);
  if (titles === 0) note(file, 'no <h1>');
  else if (titles > 1) note(file, `${titles} <h1> elements; a page has exactly one`);

  // A section the TOC and the search index both lose without an error: an
  // id-less h2-h6 never reaches headings(), so nothing downstream can notice.
  for (const { level, label } of headingsWithoutId(body)) {
    note(
      file,
      `<h${level}>${label ? ` "${label}"` : ''} has no id, so it cannot be linked to and headings() only collects headings ` +
        'with ids, so this section vanishes from On this page and from the search index with ' +
        'no error at all — the page looks fine and the reader silently loses a section of the map'
    );
  }

  // The first screen is what a reader sees before scrolling (everything before
  // the first example, or before the first section on a page without one). It
  // carries two rules: the word budget, and no version number (rule 10 — a
  // version belongs in the body, not in the opening).
  const opening = firstScreen(body);
  const found = [...new Set(versions(opening))];
  if (found.length) {
    note(
      file,
      `version number ${found.map((version) => `"${version}"`).join(', ')} in first screen ` +
        '(rule 10: name it later in the page instead)'
    );
  }

  const firstScreenWords = words(strip(opening));
  if (firstScreenWords > FIRST_SCREEN_WORDS) {
    note(file, `first screen ${firstScreenWords} words > ${FIRST_SCREEN_WORDS}`);
  }

  // Rule 11 is a warning: "must evaluate splitting" is not "must split".
  const lines = lineCount(body);
  if (lines > MAX_PAGE_LINES) {
    warn(
      file,
      `${lines} lines > ${MAX_PAGE_LINES} ` +
        '(rule 11: evaluate splitting; a warning never fails the run)'
    );
  }

  let longest = 0;
  for (const match of body.matchAll(/<p\b[^>]*>([\s\S]*?)<\/p>/g)) {
    longest = Math.max(longest, words(strip(match[1])));
  }
  if (longest > PARAGRAPH_WORDS) note(file, `paragraph ${longest} words > ${PARAGRAPH_WORDS}`);

  const alerts = (body.match(/<div class="alert alert-/g) ?? []).length;
  if (alerts > MAX_ALERTS) note(file, `${alerts} alert boxes > ${MAX_ALERTS}`);

  if (/Quick Links/.test(body)) {
    if (!/<p><strong>Quick Links<\/strong><\/p>/.test(body)) {
      note(file, 'Quick Links not in the canonical <p><strong>Quick Links</strong></p> form');
    }
    const block = /<p><strong>Quick Links<\/strong><\/p>\s*<ul>([\s\S]*?)<\/ul>/.exec(body);
    if (!block) {
      note(file, 'Quick Links heading is not followed by a <ul>');
    } else {
      const entries = (block[1].match(/<li>/g) ?? []).length;
      if (entries !== QUICK_LINK_ENTRIES) {
        note(file, `Quick Links has ${entries} entries, expected ${QUICK_LINK_ENTRIES}`);
      }
      for (const item of block[1].matchAll(/<li>([\s\S]*?)<\/li>/g)) {
        // The first entry is allowed to point at another page (that is the
        // "shortest path" when the shortest path leaves this page); in-page
        // targets were already checked by the dangling-anchor pass above.
        if (!/<a href="[^"]+">/.test(item[1])) note(file, 'Quick Links entry has no link');
        if (!/&mdash;|\u2014/.test(item[1])) note(file, 'Quick Links entry has no &mdash; gloss');
      }
    }
  }
}

report();

console.error(
  `OK: ${files.length} content page(s) pass anchors, headings and their ids, first screen, paragraphs, alerts and Quick Links shape` +
    `${warnings.length ? `, with ${warnings.length} warning(s)` : ''}.`
);
process.exit(process.exitCode ?? 0);