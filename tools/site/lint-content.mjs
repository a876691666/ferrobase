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
// Exit codes: 0 clean, 1 problems, 2 usage error.

import fs from 'node:fs';
import path from 'node:path';

import { hasTitle, headings } from '../../website/src/lib/toc.js';

const ROOT = process.cwd();
const CONTENT = path.join(ROOT, 'website/src/lib/content');
const FIRST_SCREEN_WORDS = 120;
const PARAGRAPH_WORDS = 100;
const MAX_ALERTS = 2;
const QUICK_LINK_ENTRIES = 2;
// `--ids` inventories the whole outline, not only the TOC's levels 2-3.
const ALL_LEVELS = [1, 2, 3, 4, 5, 6];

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

const words = (text) => (text.match(/[A-Za-z]{2,}/g) ?? []).length;
const strip = (html) => html.replace(/<[^>]+>/g, ' ');

const problems = [];
const note = (file, message) => problems.push(`${file}: ${message}`);

if (idsMode) {
  for (const file of files) {
    const body = fs.readFileSync(path.join(CONTENT, file), 'utf8');
    const ids = headings(body, ALL_LEVELS).map((h) => `${h.level}:${h.id}`);
    console.log(`${file}\t${ids.length}\t${ids.join(' ')}`);
  }
  process.exit(process.exitCode ?? 0);
}

for (const file of files) {
  const body = fs.readFileSync(path.join(CONTENT, file), 'utf8');

  // Every element id, not just heading ids: `<p id="planned">`, `<div
  // class="table-wrap" id="implemented">` and the landing page's `<section id>`
  // are anchors too. headings() cannot serve this sweep — it drops repeats by
  // contract (the TOC keys on id), so a duplicate check fed from it could never
  // fire. This scan is an id inventory, not another heading extractor.
  const ids = [...body.matchAll(/\bid="([^"]+)"/g)].map((m) => m[1]);
  const duplicates = [...new Set(ids.filter((id, index) => ids.indexOf(id) !== index))];
  if (duplicates.length) note(file, `duplicate id ${duplicates.join(', ')}`);

  const idSet = new Set(ids);
  for (const match of body.matchAll(/href="#([^"]+)"/g)) {
    if (!idSet.has(match[1])) note(file, `dangling anchor #${match[1]}`);
  }

  if (!hasTitle(body)) note(file, 'no <h1>');

  const pre = body.indexOf('<pre>');
  const firstScreen = words(strip(pre > 0 ? body.slice(0, pre) : body));
  if (firstScreen > FIRST_SCREEN_WORDS) {
    note(file, `first screen ${firstScreen} words > ${FIRST_SCREEN_WORDS}`);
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

if (problems.length) {
  for (const problem of problems) console.error(`FAIL ${problem}`);
  console.error(`\n${problems.length} problem(s) in ${files.length} file(s).`);
  process.exit(process.exitCode ?? 1);
}

console.error(`OK: ${files.length} content page(s) pass anchors, headings, first screen, paragraphs, alerts and Quick Links shape.`);
process.exit(process.exitCode ?? 0);