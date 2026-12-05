#!/usr/bin/env node
// Read-only tests for the single heading extractor (website/src/lib/toc.js):
// the docs "On this page" map, the linter's `--ids` inventory and the search
// index all derive from it, so its behaviour is pinned here.
//
// Why this exists: the TOC used to render above the page's own <h1>, and its
// logic lived inside a .svelte component, so the only way to check it was
// `npm run site:build` — which writes .svelte-kit/ and build/ and therefore
// cannot run while parallel lanes share this checkout. These tests import the
// plain module and read the component source; nothing is built, nothing is
// written.
//
// Usage: node tools/site/test-toc.mjs
// Exit codes: 0 all pass, 1 a test failed.

import assert from 'node:assert/strict';
import fs from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

import {
  MIN_TOC_ENTRIES,
  headings,
  splitArticle,
  tableOfContents
} from '../../website/src/lib/toc.js';

const HERE = path.dirname(fileURLToPath(import.meta.url));
const ROOT = path.resolve(HERE, '../..');
const COMPONENT = path.join(ROOT, 'website/src/lib/components/DocsArticle.svelte');
const CONTENT = path.join(ROOT, 'website/src/lib/content');

const tests = [];
const test = (name, fn) => tests.push({ name, fn });

// --- headings() -------------------------------------------------------------

test('h1 is excluded; h2/h3 are included in document order', () => {
  const html = `
    <h1 id="page">Page title</h1>
    <p>Intro.</p>
    <h3 id="third">A third-level heading</h3>
    <h2 id="first">A second-level heading</h2>
    <h4 id="deep">Too deep to list</h4>
    <h2 id="second">Another second level</h2>`;
  assert.deepEqual(headings(html), [
    { level: 3, id: 'third', label: 'A third-level heading' },
    { level: 2, id: 'first', label: 'A second-level heading' },
    { level: 2, id: 'second', label: 'Another second level' }
  ]);
});

test('a heading without an id is skipped', () => {
  const html = `
    <h2>No id here</h2>
    <h2 id="kept">Kept</h2>
    <h3 class="x">Also no id</h3>
    <h3 id="kept-3" class="x">Kept three</h3>`;
  assert.deepEqual(headings(html), [
    { level: 2, id: 'kept', label: 'Kept' },
    { level: 3, id: 'kept-3', label: 'Kept three' }
  ]);
});

test('inner tags are stripped and the entities the component decoded are decoded', () => {
  const html = [
    '<h2 id="a"><code>app.dao()</code> &amp; friends</h2>',
    '<h3 id="b">Ranges &ndash; dash &mdash; em &quot;quoted&quot; &#x27;single&#x27; &lt;tag&gt; &nbsp;end</h3>'
  ].join('\n');
  assert.deepEqual(headings(html), [
    { level: 2, id: 'a', label: 'app.dao() & friends' },
    {
      level: 3,
      id: 'b',
      label: 'Ranges \u2013 dash \u2014 em "quoted" \'single\' <tag> end'
    }
  ]);
});

test('an empty label is skipped (nothing to click on)', () => {
  const html = '<h2 id="empty">   <span></span>  </h2><h2 id="real">Real</h2>';
  assert.deepEqual(headings(html), [{ level: 2, id: 'real', label: 'Real' }]);
});

test('duplicate ids: the first occurrence wins, later ones are dropped', () => {
  // Choice: keep-first. Ids are unique in the current corpus (asserted against
  // every page below), so this is defensive — and a keyed #each on item.id
  // throws in Svelte if two entries share a key.
  const html = `
    <h2 id="dup">First</h2>
    <h3 id="dup">Second, same id</h3>
    <h2 id="other">Other</h2>`;
  assert.deepEqual(headings(html), [
    { level: 2, id: 'dup', label: 'First' },
    { level: 2, id: 'other', label: 'Other' }
  ]);
});

test('empty or non-string input yields no headings', () => {
  assert.deepEqual(headings(''), []);
  assert.deepEqual(headings(undefined), []);
  assert.deepEqual(headings(null), []);
});

test('attribute order does not matter: `<h2 class="x" id="y">` is found', () => {
  // The case prepare.mjs's `/<h([23]) id="/` required id to be the first
  // attribute and therefore missed: the search index silently lost the section,
  // with no error and no failing build.
  const html = [
    '<h2 class="x" id="after-class">After class</h2>',
    '<h3 data-level="3" class="z" id="after-two">After two attributes</h3>',
    '<h2 id="first" class="x">Id first still works</h2>'
  ].join('\n');
  assert.deepEqual(headings(html), [
    { level: 2, id: 'after-class', label: 'After class' },
    { level: 3, id: 'after-two', label: 'After two attributes' },
    { level: 2, id: 'first', label: 'Id first still works' }
  ]);
});

test('both apostrophe spellings decode to the same quote', () => {
  const html = '<h2 id="a">&#39;decimal&#39; and &#x27;hex&#x27;</h2>';
  assert.deepEqual(headings(html), [
    { level: 2, id: 'a', label: "'decimal' and 'hex'" }
  ]);
});

test('the entities the pages use still decode through the one table', () => {
  const html = [
    '<h2 id="a">&amp; &lt; &gt; &quot;q&quot; &ndash; &mdash; &nbsp;x</h2>',
    '<h3 id="b">&hellip; &rarr; &harr; &le; &ge; &times;</h3>'
  ].join('\n');
  assert.deepEqual(headings(html), [
    { level: 2, id: 'a', label: '& < > "q" \u2013 \u2014 x' },
    { level: 3, id: 'b', label: '\u2026 \u2192 \u2194 \u2264 \u2265 \u00d7' }
  ]);
});

test('level filter: default [2,3]; all six levels include h1 and h4; [2] excludes h3', () => {
  const outline = [
    '<h1 id="one">One</h1>',
    '<h2 id="two">Two</h2>',
    '<h3 id="three">Three</h3>',
    '<h4 id="four">Four</h4>',
    '<h5 id="five">Five</h5>',
    '<h6 id="six">Six</h6>'
  ].join('');
  assert.deepEqual(headings(outline).map((h) => h.level), [2, 3], 'default is the TOC levels');
  assert.deepEqual(headings(outline, [2, 3]).map((h) => h.level), [2, 3]);
  const all = headings(outline, [1, 2, 3, 4, 5, 6]);
  assert.deepEqual(all.map((h) => h.level), [1, 2, 3, 4, 5, 6], 'all six levels, in order');
  assert.ok(all.some((h) => h.id === 'one'), 'h1 is included when asked for');
  assert.ok(all.some((h) => h.id === 'four'), 'h4 is included when asked for');
  assert.deepEqual(headings(outline, [2]).map((h) => h.id), ['two'], '[2] excludes h3');
  assert.deepEqual(headings(outline, [4]).map((h) => h.id), ['four']);
  assert.deepEqual(headings(outline, []), [], 'an empty filter lists nothing');
});

test('a heading without an id is skipped at every level', () => {
  const html = [
    '<h1>No id one</h1>',
    '<h2 class="x">No id two</h2>',
    '<h3 id="kept">Kept</h3>',
    '<h4>No id four</h4>',
    '<h5>No id five</h5>',
    '<h6>No id six</h6>'
  ].join('');
  assert.deepEqual(headings(html, [1, 2, 3, 4, 5, 6]), [
    { level: 3, id: 'kept', label: 'Kept' }
  ]);
  for (const level of [1, 2, 3, 4, 5, 6]) {
    for (const item of headings(html, [level])) {
      assert.ok(item.id && item.label, `level ${level}: only id-bearing headings survive`);
    }
  }
  // An attribute that merely looks like an id position must not match.
  assert.deepEqual(headings('<h2 class="x">x</h2>', [1, 2, 3, 4, 5, 6]), []);
});

test('the heading extractor exists once: the other consumers import it', () => {
  // The consolidation is the point of this test file: a second extractor is how
  // prepare.mjs drifted (id-first assumption) and how lint-content.mjs drifted
  // (no label, no entity decode). Assert the copies stay deleted.
  for (const file of ['tools/site/lint-content.mjs', 'website/tools/prepare.mjs']) {
    const source = fs.readFileSync(path.join(ROOT, file), 'utf8');
    assert.ok(!/<h\(/.test(source), `${file} must not carry its own heading regex`);
    assert.ok(!/matchAll\(\s*\/\s*<h/.test(source), `${file} must iterate via headings()`);
    assert.match(source, /from ['"][^'"]*toc\.js['"]/, `${file} must import the shared extractor`);
  }
  // prepare.mjs also used to own an entity table (and decoded `&#39;` only).
  const prepare = fs.readFileSync(path.join(ROOT, 'website/tools/prepare.mjs'), 'utf8');
  assert.ok(!/replace\(\s*\/&/.test(prepare), 'prepare.mjs must not decode entities itself');
});

// --- splitArticle() ---------------------------------------------------------

test('headings: attribute order, quote style, tag case and a data-id decoy', () => {
  const html = [
    '<h2 class="x" id="after-class">A</h2>',
    "<h2 id='single'>B</h2>",
    '<H2 ID="upper">C</H2>',
    '<h2 data-id="trap">D</h2>',
    '<h2 id="real">E</h2>'
  ].join('\n');
  const found = headings(html).map((h) => h.id);
  assert.deepEqual(found, ['after-class', 'single', 'upper', 'real']);
  assert.ok(!found.includes('trap'), 'data-id is not an id');
});

test('headings: a label wrapped across source lines collapses to one line', () => {
  const html = '<h2 id="wraped">Token\n  lifetimes and\n  templates</h2>';
  assert.equal(headings(html)[0].label, 'Token lifetimes and templates');
});

test('splitArticle: one h1 — head holds the title and its opening paragraph', () => {
  const body = '<h1 id="title">Title</h1>\n<p>Body.</p>\n<h2 id="s">Section</h2>';
  const { head, rest } = splitArticle(body);
  assert.equal(head, '<h1 id="title">Title</h1>\n<p>Body.</p>');
  assert.equal(rest, '\n<h2 id="s">Section</h2>');
  assert.equal(head + rest, body, 'reassembly must be lossless');
});

test('splitArticle: the at-a-glance header travels with the title', () => {
  const body = [
    '<h1 id="t">Title</h1>',
    '<p class="lede">A definition.</p>',
    '<p>Reach for it when you need it.</p>',
    '<p><strong>Quick Links</strong></p>',
    '<ul><li><a href="#a">A</a></li></ul>',
    '<h2 id="a">Section</h2>',
    '<p>Body.</p>'
  ].join('\n');
  const { head, rest } = splitArticle(body);
  assert.ok(head.includes('A definition.'), 'lede stays above the TOC');
  assert.ok(head.includes('Reach for it when you need it.'), 'the when-to-use sentence stays above the TOC');
  assert.ok(head.includes('Quick Links'), 'the Quick Links block stays above the TOC');
  assert.ok(rest.startsWith('\n<h2 id="a">'), 'the TOC lands at the first heading, not mid-introduction');
  assert.equal(head + rest, body, 'reassembly must be lossless');
});

test('splitArticle: a page that opens with an example keeps the TOC above the example', () => {
  // The TOC has to land on the first screen. An example may be a hundred lines,
  // so it starts below the map instead of above it.
  const body = '<h1 id="t">T</h1>\n<p class="lede">D</p>\n<pre><code>let x = 1;</code></pre>\n<h2 id="s">S</h2>';
  const { head, rest } = splitArticle(body);
  assert.equal(head, '<h1 id="t">T</h1>\n<p class="lede">D</p>');
  assert.ok(rest.startsWith('\n<pre>'), 'the example is body, not header');
  assert.equal(head + rest, body, 'reassembly must be lossless');
});

test('splitArticle: a card grid intro stays below the TOC (content, not title)', () => {
  // A `<div class="cards">` grid is page content, not the at-a-glance header, so
  // it must not be dragged above the TOC. No docs page opens this way today —
  // this pins the decision so a future one does not silently change it.
  const body = '<h1 id="t">T</h1>\n<div class="cards"><a href="#a">A</a></div>\n<h2 id="a">A</h2>';
  const { head, rest } = splitArticle(body);
  assert.equal(head, '<h1 id="t">T</h1>');
  assert.ok(rest.startsWith('\n<div class="cards">'), 'the grid stays in the body');
});

test('splitArticle: a heading straight after the title leaves the TOC immediately below it', () => {
  const body = '<h1 id="t">T</h1><h2 id="s">S</h2>';
  const { head, rest } = splitArticle(body);
  assert.equal(head, '<h1 id="t">T</h1>');
  assert.equal(rest, '<h2 id="s">S</h2>');
});

test('splitArticle: two h1s — cut at the first close; the second stays in rest', () => {
  const body = '<h1 id="a">First</h1><p>Mid.</p><h1 id="b">Second</h1><p>End.</p>';
  const { head, rest } = splitArticle(body);
  assert.equal(head, '<h1 id="a">First</h1><p>Mid.</p>');
  assert.equal(rest, '<h1 id="b">Second</h1><p>End.</p>');
  assert.equal(head + rest, body);
  assert.equal(head.match(/<h1/g).length, 1);
  assert.equal(rest.match(/<h1/g).length, 1, 'the second title is neither lost nor copied');
});

test('splitArticle: no h1 — head empty, rest is the whole body', () => {
  const body = '<p>No title.</p><h2 id="s">Section</h2>';
  const { head, rest } = splitArticle(body);
  assert.equal(head, '');
  assert.equal(rest, body);
});

test('splitArticle: empty input is empty on both sides', () => {
  assert.deepEqual(splitArticle(''), { head: '', rest: '' });
  assert.deepEqual(splitArticle(undefined), { head: '', rest: '' });
});

test('splitArticle tolerates a spaced closing tag', () => {
  const { head, rest } = splitArticle('<h1 id="a">T</h1 ><p>x</p><h2 id="s">S</h2>');
  assert.equal(head, '<h1 id="a">T</h1 ><p>x</p>');
  assert.equal(rest, '<h2 id="s">S</h2>');
});

// --- threshold --------------------------------------------------------------

test('<4 entries still renders no TOC; 4 entries does', () => {
  const section = (n) =>
    Array.from({ length: n }, (_, i) => `<h2 id="s${i}">Section ${i}</h2>`).join('\n');
  assert.equal(MIN_TOC_ENTRIES, 4, 'the threshold is the historical four');
  assert.deepEqual(tableOfContents(`<h1 id="t">T</h1>${section(3)}`), []);
  assert.equal(tableOfContents(`<h1 id="t">T</h1>${section(4)}`).length, 4);
  // An h1 never counts toward the threshold.
  assert.deepEqual(tableOfContents(`<h1 id="t">T</h1>${section(2)}<h1 id="u">U</h1>`), []);
});

// --- component wiring -------------------------------------------------------

test('the component renders head, then the TOC, then the rest, using the shared threshold', () => {
  const source = fs.readFileSync(COMPONENT, 'utf8');
  const headAt = source.indexOf('{@html parts.head}');
  const tocAt = source.indexOf('<nav class="page-toc"');
  const restAt = source.indexOf('{@html parts.rest}');
  assert.ok(headAt >= 0, 'DocsArticle must render the split head');
  assert.ok(tocAt >= 0, 'DocsArticle must still render the TOC nav');
  assert.ok(restAt >= 0, 'DocsArticle must render the split rest');
  assert.ok(headAt < tocAt, 'the h1 must come before the TOC');
  assert.ok(tocAt < restAt, 'the TOC must come before the rest of the body');
  assert.match(source, /tableOfContents\(pageData\.body\)/, 'component uses the tested threshold');
  assert.match(source, /splitArticle\(pageData\.body\)/, 'component uses the tested splitter');
});

// --- the real corpus --------------------------------------------------------

test('every docs body splits losslessly; no page puts its h1 in the TOC', () => {
  const pages = JSON.parse(fs.readFileSync(path.join(CONTENT, 'pages.json'), 'utf8'));
  assert.ok(pages.length > 0, 'pages.json names the documented pages');
  for (const page of pages) {
    const body = fs.readFileSync(path.join(CONTENT, `${page.name}.html`), 'utf8');
    const { head, rest } = splitArticle(body);
    assert.equal(head + rest, body, `${page.name}.html: split must be lossless`);
    const close = /<\/h1\s*>/i.exec(body);
    if (close) {
      assert.equal((head.match(/<h1\b/g) ?? []).length, 1, `${page.name}.html: head holds exactly one <h1>`);
      assert.ok(!/<h[23]\b/.test(head), `${page.name}.html: no TOC entry may render above the TOC itself`);
      assert.ok(head.length >= close.index + close[0].length, `${page.name}.html: head covers the title`);
      assert.ok(!head.includes('</body>'), `${page.name}.html: head must not swallow the page`);
    } else {
      assert.equal(head, `${page.name}.html: no h1 means an empty head`);
    }
    for (const item of headings(body)) {
      assert.ok([2, 3].includes(item.level), `${page.name}.html: only h2/h3 are TOC entries`);
      assert.ok(item.id && item.label, `${page.name}.html: entries are clickable`);
    }
  }
});

test('the rendered TOC entry count matches the threshold contract per page', () => {
  const pages = JSON.parse(fs.readFileSync(path.join(CONTENT, 'pages.json'), 'utf8'));
  for (const page of pages) {
    const body = fs.readFileSync(path.join(CONTENT, `${page.name}.html`), 'utf8');
    const found = headings(body);
    assert.equal(found.length, new Set(found.map((i) => i.id)).size, `${page.name}.html: unique ids`);
    const rendered = tableOfContents(body);
    if (found.length >= MIN_TOC_ENTRIES) {
      assert.equal(rendered.length, found.length, `${page.name}.html: renders all entries`);
    } else {
      assert.deepEqual(rendered, [], `${page.name}.html: under threshold renders nothing`);
    }
  }
});

// --- runner -----------------------------------------------------------------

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

// Informational only: which documented pages fall under the four-entry
// threshold today, i.e. render no "On this page" box at all. Content lanes edit
// these files in parallel, so this is reported, not asserted.
try {
  const pages = JSON.parse(fs.readFileSync(path.join(CONTENT, 'pages.json'), 'utf8'));
  const silent = pages
    .filter((page) => tableOfContents(fs.readFileSync(path.join(CONTENT, `${page.name}.html`), 'utf8')).length === 0)
    .map((page) => page.name);
  console.log(`# note: no TOC under threshold on ${silent.length} of ${pages.length} docs pages: ${silent.join(', ') || '(none)'}`);
} catch {
  // A listing failure must never turn a passing test run red.
}

process.exit(failed === 0 ? 0 : 1);