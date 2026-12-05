#!/usr/bin/env node
// Read-only tests for OutlineRail.svelte (website/src/lib/components/):
// the docs page's sticky "On this page" rail and its <1080px <details>
// fallback. The component has no imports and no script beyond the props, so
// there is nothing to mount — like tools/site/test-toc.mjs, these tests read
// the component source and pin the observable markup and responsive CSS.
// Nothing is built and nothing is written, so this runs beside the other
// docs lanes.
//
// What is pinned is the contract the rest of the site depends on: the empty
// guard, the `.page-outline` / `.outline-desktop` / `.outline-title` /
// `.outline-mobile` / `.outline-item` / `.outline-link` names, `#id` hrefs
// (never base-prefixed), `data-folded`, the folded caret, h3 indentation, the
// sticky offset below `--header-h`, and the 1080px breakpoint. 04's app.js
// queries those classes; if a rename is intended, this file changes with it.
//
// Usage: node tools/site/test-outline.mjs
// Exit codes: 0 all pass, 1 a test failed.

import assert from 'node:assert/strict';
import fs from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

const HERE = path.dirname(fileURLToPath(import.meta.url));
const ROOT = path.resolve(HERE, '../..');
const COMPONENT = path.join(ROOT, 'website/src/lib/components/OutlineRail.svelte');
const source = fs.readFileSync(COMPONENT, 'utf8');

const tests = [];
const test = (name, fn) => tests.push({ name, fn });

const count = (needle) => source.split(needle).length - 1;

/** Body of the first `selector { ... }` rule, or null. */
function rule(selector, css = source) {
  const escaped = selector.replace(/[.*+?^${}()|[\]\\]/g, '\\$&');
  const match = new RegExp(`${escaped}\\s*\\{([^}]*)\\}`).exec(css);
  return match ? match[1] : null;
}

/** A braced block starting at `open` (media query), braces balanced. */
function block(open, css = source) {
  const start = css.indexOf(open);
  if (start < 0) return null;
  let depth = 0;
  for (let i = start; i < css.length; i += 1) {
    if (css[i] === '{') depth += 1;
    else if (css[i] === '}') {
      depth -= 1;
      if (depth === 0) return css.slice(start, i + 1);
    }
  }
  return null;
}

const lists = [...source.matchAll(/<ul\b[^>]*>[\s\S]*?<\/ul>/g)].map((match) => match[0]);
const details = /<details class="outline-mobile">[\s\S]*?<\/details>/.exec(source)?.[0] ?? null;
const normalize = (markup) => markup.replace(/\s+/g, ' ').trim();
const media = block('@media (max-width: 1080px)');

// --- props and the empty state ----------------------------------------------

test('the component declares `outline`, empty by default', () => {
  assert.match(source, /export let outline = \[\];/);
});

test('an empty outline renders no navigation at all', () => {
  const open = source.indexOf('{#if outline.length > 0}');
  const close = source.indexOf('{/if}', open);
  assert.ok(open >= 0, 'the rail must be guarded by the empty check');
  assert.ok(close > open, 'the guard must wrap the markup');
  const guarded = source.slice(open, close + '{/if}'.length);
  assert.match(guarded, /<aside class="page-outline">/, 'the whole rail lives inside the guard');
  assert.match(guarded, /<\/aside>/);
  assert.equal(count('{#if outline.length > 0}'), 1, 'exactly one guard');
  assert.equal(count('{:else}'), 0, 'no empty shell is rendered as a fallback');
  const outside = source.replace(guarded, '');
  assert.ok(!/<aside\b/.test(outside), 'no second rail outside the guard');
});

// --- desktop rail ------------------------------------------------------------

test('desktop: a sticky nav labelled "On this page"', () => {
  assert.match(source, /<nav class="outline-desktop" aria-label="On this page">/);
  assert.match(source, /<p class="outline-title">On this page<\/p>/);
  const sticky = rule('.outline-desktop');
  assert.ok(sticky, '.outline-desktop is styled');
  assert.match(sticky, /position:\s*sticky/, 'the desktop rail sticks');
  assert.match(
    sticky,
    /top:\s*calc\(var\(--header-h\)\s*\+/,
    'it sits below the fixed header, offset from --header-h'
  );
});

// --- narrow drawer -----------------------------------------------------------

test('narrow: the same list becomes a native <details> drawer', () => {
  assert.ok(details, '<details class="outline-mobile"> is rendered');
  assert.match(details, /<summary>On this page<\/summary>/);
  assert.match(details, /<\/details>/);
  assert.equal(count('<details class="outline-mobile">'), 1, 'one native drawer');
});

test('the 1080px breakpoint swaps the rail for the drawer', () => {
  assert.ok(media, '@media (max-width: 1080px) matches the docs grid breakpoint');
  assert.match(rule('.outline-desktop', media) ?? '', /display:\s*none/, 'desktop nav hidden');
  assert.match(rule('.outline-mobile', media) ?? '', /display:\s*block/, 'drawer shown');
  assert.match(
    rule('.outline-mobile') ?? '',
    /display:\s*none/,
    'the drawer stays hidden on desktop'
  );
});

test('an open drawer is not clipped', () => {
  const mobile = rule('.outline-mobile', media);
  assert.ok(mobile, '.outline-mobile has a narrow-screen rule');
  assert.doesNotMatch(mobile, /max-height/, 'no max-height on the drawer');
  assert.doesNotMatch(mobile, /overflow[^:;]*:\s*(?:hidden|clip)/, 'no overflow clipping');
  assert.ok(rule('.outline-mobile summary', media), 'the summary is styled as the drawer label');
});

// --- entries -----------------------------------------------------------------

test('every entry links to its #id and carries the fold state', () => {
  assert.equal(count('href="#{item.id}"'), 2, 'desktop and narrow render the same #id anchors');
  assert.equal(count('data-folded={item.folded}'), 2, 'the fold state reaches the DOM');
  assert.equal(count('{item.label}'), 2, 'the label is rendered, not re-derived');
  assert.equal(count('class:outline-h2={item.level === 2}'), 2);
  assert.equal(count('class:outline-h3={item.level === 3}'), 2);
  assert.ok(!source.includes('$app/paths'), 'page-internal anchors must not import $app/paths');
  assert.ok(!/\{base\}/.test(source), 'page-internal anchors must not be base-prefixed');
});

test('desktop and narrow render the same list, once each', () => {
  assert.equal(lists.length, 2, 'one list for the rail and one for the drawer');
  assert.equal(normalize(lists[0]), normalize(lists[1]), 'the two renderings cannot drift apart');
  for (const list of lists) {
    assert.match(list, /\{#[Ee]ach outline as item \(item\.id\)\}/, 'keys keep the list stable');
    assert.match(list, /href="#\{item\.id\}"/);
    assert.match(list, /class="outline-item"/);
  }
});

test('a folded entry is marked with data-folded and a caret', () => {
  const slot = rule('.outline-link::before');
  assert.ok(slot, 'every row reserves the marker slot');
  assert.match(slot, /content:\s*["']▸["']/, 'the reserved slot is the caret');
  assert.match(slot, /visibility:\s*hidden/, 'unfolded rows do not show a caret');
  const folded = rule(".outline-link[data-folded='true']::before");
  assert.ok(folded, 'folded links get a marker');
  assert.match(folded, /visibility:\s*visible/, 'folded rows reveal the caret');
});

test('a folded entry is emphasised and an h3 is indented under its h2', () => {
  assert.match(rule(".outline-link[data-folded='true']") ?? '', /font-weight:/);
  const indent = rule('.outline-h3 .outline-link');
  assert.ok(indent, 'h3 entries have their own rule');
  assert.match(indent, /padding-left:\s*\d+px/);
  assert.ok(!rule('.outline-h2 .outline-link'), 'h2 entries stay at the left edge');
});

// --- styling and runtime seams ----------------------------------------------

test('the styles are scoped in the component, not in site.css', () => {
  assert.equal(count('<style>'), 1);
  assert.equal(count('</style>'), 1);
  const style = source.slice(source.indexOf('<style>') + '<style>'.length, source.indexOf('</style>'));
  assert.match(style, /\.page-outline\s*\{/);
  assert.ok(!/@import/.test(style), 'the component imports no stylesheet');
});

test('the rail is a landmark, SSR-safe, and exposes the .current seam', () => {
  assert.match(source, /aria-label="On this page"/);
  assert.match(
    source,
    /:global\(\.page-outline \.outline-link\.current\)/,
    'app.js adds .current at runtime; the component must style it'
  );
  assert.ok(!/\bwindow\b/.test(source), 'no direct window access (csr = false)');
  assert.ok(!/\bdocument\b/.test(source), 'no direct document access (csr = false)');
  assert.ok(!/onMount|onDestroy/.test(source), 'the rail needs no client lifecycle');
});

// --- runner ------------------------------------------------------------------

let failed = 0;
for (const [index, { name, fn }] of tests.entries()) {
  try {
    fn();
    console.log(`ok ${index + 1} - ${name}`);
  } catch (error) {
    failed += 1;
    console.log(`not ok ${index + 1} - ${name}`);
    console.log(
      String(error.message)
        .split('\n')
        .map((line) => `  ${line}`)
        .join('\n')
    );
  }
}
console.log(`\n1..${tests.length}`);
console.log(failed === 0 ? `# all ${tests.length} tests passed` : `# ${failed} of ${tests.length} tests failed`);

process.exit(failed === 0 ? 0 : 1);