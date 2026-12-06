#!/usr/bin/env node
// Read-only tests for the single heading extractor (website/src/lib/toc.js):
// the docs "On this page" map, the linter's `--ids` inventory and the search
// index all derive from it, so its behaviour is pinned here. The content
// linter's own checks are pinned here too, because the linter is a script and
// this is the read-only harness that already reads the corpus: one title per
// page, no heading that cannot be linked, no page the build never renders, no
// version number on the first screen, and rule 11's line warning. The
// fixture-driven tests point the linter at a throwaway corpus through
// FERROBASE_CONTENT_DIR, so a rule no page currently violates is still proven
// to fire.
//
// Why this exists: the TOC used to render above the page's own <h1>, and its
// logic lived inside a .svelte component, so the only way to check it was
// `npm run site:build` — which writes .svelte-kit/ and build/ and therefore
// cannot run while parallel lanes share this checkout. These tests import the
// plain module, read the component source and run the linter as a read-only
// child process; nothing is built, nothing is written.
//
// Usage: node tools/site/test-toc.mjs
// Exit codes: 0 all pass, 1 a test failed.

import assert from 'node:assert/strict';
import { spawnSync } from 'node:child_process';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

import {
  MIN_TOC_ENTRIES,
  drawerBlocks,
  drawerConfigProblems,
  firstScreen,
  headings,
  lineCount,
  outlineFor,
  requestMethods,
  splitArticle,
  tableOfContents,
  titleCount,
  versions
} from '../../website/src/lib/toc.js';
import { drawerSections } from '../../website/src/lib/site.js';

const HERE = path.dirname(fileURLToPath(import.meta.url));
const ROOT = path.resolve(HERE, '../..');
const COMPONENT = path.join(ROOT, 'website/src/lib/components/DocsArticle.svelte');
const CONTENT = path.join(ROOT, 'website/src/lib/content');
const LINT = path.join(ROOT, 'tools/site/lint-content.mjs');
const ALL_LEVELS = [1, 2, 3, 4, 5, 6];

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

test('entities decode in exactly one pass: &amp;lt; comes out as &lt;', () => {
  // The table used to be applied as one split().join() per entry, so a
  // replacement was re-scanned by later passes: `&amp;lt;` became `&lt;` on the
  // `&amp;` pass and then `<` on the `&lt;` pass, inventing a tag the page never
  // had. Each entity must be consumed once, and inserted text never re-read.
  const html = [
    '<h2 id="escaped">&amp;lt; is entity text, not a tag</h2>',
    '<h3 id="doubled">&amp;amp; stays an ampersand entity</h3>',
    '<h4 id="once">&lt;tag&gt; still decodes once</h4>'
  ].join('\n');
  assert.deepEqual(
    headings(html, [2, 3, 4]).map((item) => item.label),
    ['&lt; is entity text, not a tag', '&amp; stays an ampersand entity', '<tag> still decodes once']
  );
});

test('titleCount counts h1 tags with or without an id', () => {
  // The linter needs the count, not just "is there a title": a page with two
  // <h1>s is an error. Both spellings of "no title" and the `h10` decoy are here
  // because `/<h1\b/` is easy to get wrong in either direction.
  assert.equal(titleCount(''), 0);
  assert.equal(titleCount(undefined), 0);
  assert.equal(titleCount('<p>no title</p><h2 id="s">S</h2>'), 0);
  assert.equal(titleCount('<h1 id="a">One</h1>'), 1);
  assert.equal(titleCount('<h1>One</h1><p>x</p><H1 id="b">Two</H1>'), 2, 'tag case does not matter');
  assert.equal(titleCount('<h10>not a heading</h10>'), 0, 'h10 is not h1');
});

// Source with comments and quoted string literals removed. Used only by the
// extractor lock below, so it can afford to be a heuristic: what survives is the
// *code* — including a regex literal, which is what a second extractor needs.
// Stripping comments first matters because the previous version of that lock
// failed on a comment that merely mentioned `<h(`, and stripping literals after
// that keeps error messages (`'no <h1>'`) from tripping it. It can only ever be
// lenient (a regex that happens to contain a quote fragment gets mangled); it is
// never stricter than the code it reads.
const codeOnly = (source) =>
  source
    .replace(/\/\*[\s\S]*?\*\//g, '')
    .replace(/(^|[^:])\/\/[^\n]*/g, '$1')
    .replace(/'(?:[^'\\\n]|\\.)*'/g, "''")
    .replace(/"(?:[^"\\\n]|\\.)*"/g, '""')
    .replace(/`(?:[^`\\]|\\.)*`/g, '``');

test('the linter inventory is the shared extractor, not a copy (behavioural)', () => {
  // The lock against a second extractor is behavioural, not textual: run the
  // linter's `--ids` path over the corpus and compare it, page by page, with
  // headings(..., ALL_LEVELS) computed here. A copy with different rules
  // diverges — prepare.mjs's old `/<h([23]) id="/` required id to be the first
  // attribute, so `<h2 class="x" id="y">` silently vanished — while a comment
  // that merely mentions `<h(` does not, which is where the old source-grep lock
  // was both porous and brittle.
  const pages = JSON.parse(fs.readFileSync(path.join(CONTENT, 'pages.json'), 'utf8'));
  const run = spawnSync(process.execPath, [LINT, '--ids'], { cwd: ROOT, encoding: 'utf8' });
  const rows = run.stdout.trimEnd().split('\n').filter(Boolean).map((line) => line.split('\t'));
  assert.equal(rows.length, pages.length, `one inventory row per page\n${run.stderr}`);
  const inventory = new Map(rows.map(([file, count, ids]) => [file, { count: Number(count), ids }]));
  for (const page of pages) {
    const file = `${page.name}.html`;
    const body = fs.readFileSync(path.join(CONTENT, file), 'utf8');
    const expected = headings(body, ALL_LEVELS);
    const row = inventory.get(file);
    assert.ok(row, `${file} missing from the linter inventory`);
    assert.equal(
      row.ids,
      expected.map((item) => `${item.level}:${item.id}`).join(' '),
      `${file}: the linter inventory must equal headings()`
    );
    assert.equal(row.count, expected.length, `${file}: the linter count must equal headings().length`);
  }
});

test('the other consumers import the shared extractor instead of re-implementing it', () => {
  // prepare.mjs cannot be driven behaviourally from here: importing it writes
  // `static/sitemap.xml` and `static/assets/search-index.js`, which is outside
  // this lane's boundary and a side effect a read-only test must not have. So
  // its lock stays source-level, but narrowed: comments and literals are removed
  // first, and what is left must not contain a heading tag at all — a regex
  // literal or a `new RegExp` pattern would.
  for (const file of ['tools/site/lint-content.mjs', 'website/tools/prepare.mjs']) {
    const source = fs.readFileSync(path.join(ROOT, file), 'utf8');
    assert.match(source, /from ['"][^'"]*toc\.js['"]/, `${file} must import the shared extractor`);
    assert.ok(!codeOnly(source).includes('<h'), `${file} must not carry its own heading pattern`);
  }
  // prepare.mjs also used to own an entity table (and decoded `&#39;` only).
  const prepare = codeOnly(fs.readFileSync(path.join(ROOT, 'website/tools/prepare.mjs'), 'utf8'));
  assert.ok(!/replace\(\s*\/\s*&/.test(prepare), 'prepare.mjs must not decode entities itself');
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

// --- the linter's own checks, driven over a throwaway corpus -------------------

// A rule no page currently violates has no way to prove it still fires. These
// tests build a tiny corpus, point the linter at it, and assert on the exit code
// and the message, so rule 11's warning cannot rot green.
function runLint({ pages, files, args = [] }) {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'ferrobase-lint-'));
  try {
    fs.writeFileSync(path.join(dir, 'pages.json'), JSON.stringify(pages));
    for (const [name, body] of Object.entries(files)) {
      fs.writeFileSync(path.join(dir, `${name}.html`), body);
    }
    const run = spawnSync(process.execPath, [LINT, ...args], {
      cwd: ROOT,
      encoding: 'utf8',
      env: { ...process.env, FERROBASE_CONTENT_DIR: dir }
    });
    return { status: run.status, stderr: run.stderr, stdout: run.stdout };
  } finally {
    fs.rmSync(dir, { recursive: true, force: true });
  }
}

const longBody = (extra = '') =>
  `<h1 id="t">T</h1>\n<p class="lede">D.</p>\n<p><strong>Quick Links</strong></p>\n` +
  '<ul><li><a href="#t">A</a> &mdash; a.</li><li><a href="#t">B</a> &mdash; b.</li></ul>\n' +
  '<h2 id="t2">S</h2>\n<pre><code>x</code></pre>\n' +
  extra +
  '\n'.repeat(706);

test('rule 11 over 700 lines is a warning and does not change the exit code', () => {
  const run = runLint({ pages: [{ name: 'long', slug: 'long' }], files: { long: longBody() } });
  assert.equal(run.status, 0, `a long page must not fail the run\n${run.stderr}`);
  assert.match(run.stderr, /lines > 700/);
});

test('two h1 elements fail the run', () => {
  const run = runLint({
    pages: [{ name: 'two', slug: 'two' }],
    files: { two: '<h1 id="a">A</h1>\n<h1 id="b">B</h1>\n<h2 id="c">C</h2>\n<pre>x</pre>\n' }
  });
  assert.equal(run.status, 1);
  assert.match(run.stderr, /2 <h1> elements/);
});

test('a version number in the first screen fails the run', () => {
  const run = runLint({
    pages: [{ name: 'v', slug: 'v' }],
    files: { v: '<h1 id="t">T</h1>\n<p>Matches PocketBase v0.42.3 today.</p>\n<pre>x</pre>\n<h2 id="s">S</h2>\n' }
  });
  assert.equal(run.status, 1);
  assert.match(run.stderr, /version number "v0.42\.3" in first screen/);
});

test('a dead page fails a full run but not a run that names its own files', () => {
  const pages = [{ name: 'live', slug: 'live' }];
  const files = {
    live: '<h1 id="t">T</h1>\n<pre>x</pre>\n<h2 id="s">S</h2>\n',
    orphan: '<h1 id="t">T</h1>\n<pre>x</pre>\n'
  };
  const full = runLint({ pages, files });
  assert.equal(full.status, 1);
  assert.match(full.stderr, /orphan\.html: not named in pages\.json/);

  // A lane that names its own files must stay inside its own boundary.
  const narrow = runLint({ pages, files, args: ['live.html'] });
  assert.equal(narrow.status, 0, `a subset run must not report another file\n${narrow.stderr}`);
  assert.doesNotMatch(narrow.stderr, /orphan/);
});

test('an h1 without an id is the page title, never a missing anchor', () => {
  // On purpose: all 41 docs pages have an id-less <h1> (it is the page title,
  // not a TOC entry), so a rule that flagged h1 would red the whole corpus.
  const run = runLint({
    pages: [{ name: 'title', slug: 'title' }],
    files: {
      title: '<h1>Title without an id</h1>\n<p>Intro.</p>\n<pre>x</pre>\n<h2 id="s">S</h2>\n'
    }
  });
  assert.equal(run.status, 0, `h1 is not an anchor\n${run.stderr}`);
  assert.doesNotMatch(run.stderr, /has no id/);
});

test('an h2–h6 without an id fails the run and names the heading and the loss', () => {
  // headings() only collects headings that have an id, so an id-less section is
  // in neither "On this page" nor the search index — with no error anywhere
  // else. This is the positive test for that rule.
  const run = runLint({
    pages: [{ name: 'nohead', slug: 'nohead' }],
    files: {
      nohead: [
        '<h1>Title without an id</h1>',
        '<p>Intro.</p>',
        '<pre>x</pre>',
        '<h2>Vanishing section</h2>',
        '<h2 id="kept">Kept</h2>',
        '<h3 class="x">No id three</h3>',
        '<h4>No id four</h4>',
        '<h5>No id five</h5>',
        '<h6>No id six</h6>'
      ].join('\n')
    }
  });
  assert.equal(run.status, 1, `an id-less section must fail the run\n${run.stderr}`);
  const cases = [
    [2, 'Vanishing section'],
    [3, 'No id three'],
    [4, 'No id four'],
    [5, 'No id five'],
    [6, 'No id six']
  ];
  for (const [level, label] of cases) {
    assert.match(
      run.stderr,
      new RegExp(`nohead\\.html: <h${level}> "${label}" has no id, so it cannot be linked to`),
      `level ${level} must be reported and named`
    );
  }
  // The message says where the section goes and why nothing else complains.
  assert.match(run.stderr, /cannot be linked to/);
  assert.match(run.stderr, /headings\(\) only collects headings with ids/);
  assert.match(run.stderr, /vanishes from On this page/);
  assert.match(run.stderr, /search index/);
  assert.match(run.stderr, /no error at all/);
  assert.match(run.stderr, /the reader silently loses a section of the map/);
  assert.doesNotMatch(run.stderr, /<h1>/, 'the page title is not an anchor');
  assert.doesNotMatch(run.stderr, /"Kept"/, 'a heading with an id is not reported');
});

test('a quoted id-less heading decodes its entities, like the TOC would', () => {
  // The message quotes the heading it is complaining about. It must read the way
  // the TOC would read it, so the reporter and the reader agree on which
  // section is missing from the map.
  const run = runLint({
    pages: [{ name: 'ent', slug: 'ent' }],
    files: {
      ent: '<h1>T</h1>\n<p>Intro.</p>\n<pre>x</pre>\n<h2>Foo &amp; Bar &mdash; baz</h2>\n'
    }
  });
  assert.equal(run.status, 1);
  assert.match(run.stderr, /"Foo & Bar \u2014 baz" has no id/, `expected a decoded label\n${run.stderr}`);
  assert.doesNotMatch(run.stderr, /&amp;|&mdash;/, 'the message must not leak raw entities');
});

test('the missing-id check reads ids the way headings() does', () => {
  // Attribute order, single quotes and upper-case tags are all legal, and a
  // commented-out heading never renders. `data-id` is not an id (it silently
  // dropped `<h2 data-id=…>` from the search index before), so it must be
  // reported like any other id-less heading.
  const run = runLint({
    pages: [{ name: 'shapes', slug: 'shapes' }],
    files: {
      shapes: [
        '<h1>T</h1>',
        '<p>Intro.</p>',
        '<pre>x</pre>',
        '<h2 class="x" id="after-class">After class</h2>',
        "<h3 id='single'>Single-quoted id</h3>",
        '<H4 id="upper">Upper-case tag</H4>',
        '<!-- <h2>Draft in a comment</h2> -->',
        '<h2 data-id="trap">data-id is not an id</h2>'
      ].join('\n')
    }
  });
  assert.equal(run.status, 1, `the data-id decoy must fail the run\n${run.stderr}`);
  assert.match(run.stderr, /<h2> "data-id is not an id" has no id, so it cannot be linked to/);
  assert.doesNotMatch(run.stderr, /After class/, 'an id after another attribute is an id');
  assert.doesNotMatch(run.stderr, /Single-quoted id/, 'a single-quoted id is an id');
  assert.doesNotMatch(run.stderr, /Upper-case tag/, 'an upper-case tag with an id is fine');
  assert.doesNotMatch(run.stderr, /Draft in a comment/, 'a commented-out heading never renders');
});

// --- unannotated Rust blocks -------------------------------------------------
//
// The corpus is clean today (58 annotated, 232 not), so the rule that keeps a
// forgotten class loud has no page to fire on. These fixtures are the only
// proof it still fires; without them the check could rot to a no-op and every
// run would stay green.

const RUST_VIEW = (inner, preAttrs = '', codeAttrs = '') =>
  [
    '<h1 id="t">T</h1>',
    '<p>Intro.</p>',
    `<pre${preAttrs}><code${codeAttrs}>${inner}</code></pre>`,
    '<h2 id="s">S</h2>',
    ''
  ].join('\n');

test('an unannotated Rust block fails the run and names the file, block and line', () => {
  // Two signals and no class: the case a new Rust example hits when its author
  // forgets the attribute. Nothing else in the pipeline complains — Prism simply
  // highlights nothing — so this failure is the only signal the mistake exists.
  const run = runLint({
    pages: [{ name: 'rusty', slug: 'rusty' }],
    files: {
      rusty: RUST_VIEW(`fn main() {
    impl Widget {
        fn name(&amp;self) -&gt; &amp;str { &quot;w&quot; }
    }
}`)
    }
  });
  assert.equal(run.status, 1, `an unannotated Rust block must fail the run\n${run.stderr}`);
  assert.match(run.stderr, /rusty\.html: block 1 \(line 3\) looks like Rust/);
  assert.match(run.stderr, /impl\\s|let\\s/, 'the message names the shapes that fired');
  assert.match(run.stderr, /carries no language class/);
  assert.match(run.stderr, /renders without highlighting/, 'the message says what the reader loses');
  assert.match(run.stderr, /class="language-rust"/, 'the message says how to fix it');
});

test('the same block with class="language-rust" passes', () => {
  // The negative twin of the test above: same bytes, one attribute added. If
  // this fails, the rule is unusable — it would demand a class it also rejects.
  const inner = `fn main() {
    impl Widget {}
}`;
  const run = runLint({
    pages: [{ name: 'tagged', slug: 'tagged' }],
    files: { tagged: RUST_VIEW(inner, '', ' class="language-rust"') }
  });
  assert.equal(run.status, 0, `an annotated Rust block must pass\n${run.stderr}`);
  assert.doesNotMatch(run.stderr, /looks like Rust/);
});

test('a curl block with JSON passes, including a "match" inside the payload', () => {
  // Trap 1 from the ticket: `match ` is the one token prose and JSON can carry
  // by accident, and a request example is where it happens. One signal is below
  // the two-signal bar, so this block must stay silent.
  const run = runLint({
    pages: [{ name: 'http', slug: 'http' }],
    files: {
      http: RUST_VIEW(
        `curl -s -X PATCH "http://127.0.0.1:8090/api/collections/posts/records/rec1" \\
  -H "Content-Type: application/json" \\
  -d &#x27;{"match": "exact", "filter": "views &gt; 3"}&#x27;`
      )
    }
  });
  assert.equal(run.status, 0, `a curl/JSON block must not be flagged\n${run.stderr}`);
  assert.doesNotMatch(run.stderr, /looks like Rust/);
});

test('lang-rust is accepted, because Prism accepts it', () => {
  // `getLanguage()` in the vendored prism-core reads `lang(?:uage)?-rust`, so
  // `class="lang-rust"` really does highlight. A linter demanding the
  // `language-` spelling would report a block the runtime handles correctly,
  // which is the one thing a lint must never do. The docs standardise on
  // `language-rust` as house style; that is not a fact about Prism, so it is not
  // a failure.
  const run = runLint({
    pages: [{ name: 'short', slug: 'short' }],
    files: {
      short: RUST_VIEW('fn main() { impl Widget {} }', '', ' class="lang-rust"')
    }
  });
  assert.equal(run.status, 0, `lang-rust must be accepted\n${run.stderr}`);
});

test('a class on the <pre> also counts, the way Prism matches it', () => {
  // Prism's selector is `code[class*="language-"], [class*="language-"] code`,
  // so the attribute on the wrapper highlights the block too. The linter reads
  // both places for the same reason.
  const run = runLint({
    pages: [{ name: 'wrapped', slug: 'wrapped' }],
    files: {
      wrapped: RUST_VIEW('fn main() { impl Widget {} }', ' class="language-rust"')
    }
  });
  assert.equal(run.status, 0, `a <pre>-level class must be accepted\n${run.stderr}`);
});

test('a single Rust shape is enough, and every non-Rust shape is vetoed', () => {
  // The rule changed: it used to need two signals, which left 38 real Rust blocks
  // unannotated (`rust-templates` 0/2, `rust-filesystem` 1/9). One unambiguous
  // Rust shape is now enough, because a missed block is silent while a false
  // positive is caught by the veto list — which this test also pins.
  const one = runLint({
    pages: [{ name: 'one', slug: 'one' }],
    files: { one: RUST_VIEW(`let names: Vec&lt;String&gt; = app.collections();`) }
  });
  assert.equal(one.status, 1, `one Rust shape must be enough\n${one.stderr}`);

  // Each vetoed shape stays quiet even though it contains a Rust-looking line.
  for (const [name, body] of Object.entries({
    shell: 'curl -s http://127.0.0.1:8090/api/health \\\n  -H "Authorization: $TOKEN"',
    json: '{\n  "match": "exact",\n  "views": 3\n}',
    http: 'GET /api/health HTTP/1.1\nHost: 127.0.0.1',
    js: 'import PocketBase from "pocketbase";\nconst pb = new PocketBase(url);'
  })) {
    const run = runLint({
      pages: [{ name: name, slug: name }],
      files: { [name]: RUST_VIEW(body) }
    });
    assert.equal(run.status, 0, `${name} must not be flagged\n${run.stderr}`);
  }
});

test('signals are read from decoded text: a source-encoded arrow still counts', () => {
  // `rust-overview.html`'s `pub trait RoutePlugin` writes `-&gt; Result`, so its
  // two signals (`fn ` and the arrow) exist only after decoding. Matching the
  // raw source would call a real Rust block non-Rust and then never ask for its
  // class.
  const run = runLint({
    pages: [{ name: 'trait', slug: 'trait' }],
    files: {
      trait: RUST_VIEW(`pub trait RoutePlugin {
    fn name(&amp;self) -&gt; &amp;str;
    fn routes(&amp;self) -&gt; Result&lt;Vec&lt;RouteSpec&gt;, ApiError&gt; { Ok(Vec::new()) }
}`)
    }
  });
  assert.equal(run.status, 1, `an encoded arrow must still be seen\n${run.stderr}`);
  assert.match(run.stderr, /looks like Rust/);
});

test('a commented-out Rust block is not linted, because Prism never sees it', () => {
  const run = runLint({
    pages: [{ name: 'draft', slug: 'draft' }],
    files: {
      draft: '<h1 id="t">T</h1>\n<p>Intro.</p>\n<!-- <pre><code>fn a() { impl B {} }</code></pre> -->\n<h2 id="s">S</h2>\n'
    }
  });
  assert.equal(run.status, 0, `a commented-out block never renders\n${run.stderr}`);
  assert.doesNotMatch(run.stderr, /looks like Rust/);
});

test('the real corpus annotates every Rust block and nothing else', () => {
  // The calibration the rule was tuned against, asserted so it cannot drift
  // silently: ticket 02 annotated exactly 58 blocks, and this check must agree
  // with that number rather than fight it. A change to RUST_SIGNALS that starts
  // flagging the borderline set shows up here as a count, with the offending
  // page named by the linter's own run.
  const PRE = /<pre\b([^>]*)>([\s\S]*?)<\/pre>/g;
  const CODE = /^\s*<code\b([^>]*)>([\s\S]*?)<\/code>/;
  let annotated = 0;
  let blocks = 0;
  for (const file of fs.readdirSync(CONTENT).filter((name) => name.endsWith('.html'))) {
    const body = fs.readFileSync(path.join(CONTENT, file), 'utf8');
    for (const match of body.matchAll(PRE)) {
      const code = CODE.exec(match[2]);
      if (!code) continue;
      blocks += 1;
      if (/\blang(?:uage)?-rust\b/i.test(`${match[1]} ${code[1]}`)) annotated += 1;
    }
  }
  assert.equal(annotated, 96, 'every block the shared rule calls Rust is annotated');
  assert.equal(blocks - annotated, 194, 'the remaining blocks carry no language class');

  // And the linter agrees: a full run is clean, so nothing unannotated looks
  // Rust under the shipped rule.
  const run = spawnSync(process.execPath, [LINT], { cwd: ROOT, encoding: 'utf8' });
  assert.equal(run.status, 0, `the real corpus must pass the Rust-block check\n${run.stderr}`);
  assert.doesNotMatch(run.stderr, /looks like Rust/);
});

// --- the checks the linter drives ---------------------------------------------

test('lineCount matches wc -l, so a reported count can be checked in the shell', () => {
  assert.equal(lineCount('a\nb\n'), 2, 'two newlines is two lines');
  assert.equal(lineCount('a\nb'), 1, 'an unterminated last line is not counted by wc -l');
  assert.equal(lineCount(''), 0);
});

test('firstScreen stops at the example, and at the first section when there is none', () => {
  assert.equal(firstScreen('<h1>T</h1><p>intro</p><pre>x</pre><p>body</p>'), '<h1>T</h1><p>intro</p>');
  assert.equal(
    firstScreen('<h1>T</h1><p>intro</p><h2 id="s">S</h2><p>body</p>'),
    '<h1>T</h1><p>intro</p>',
    'a page with no example still has a first screen: everything before its first section'
  );
  assert.equal(
    firstScreen('<h1>T</h1><pre class="x">code</pre><h2 id="s">S</h2>'),
    '<h1>T</h1>',
    'the example tag may carry attributes'
  );
});

test('titleCount ignores a commented-out title', () => {
  assert.equal(titleCount('<h1>T</h1><!-- <h1>draft</h1> -->'), 1);
  assert.equal(titleCount('<!-- <h1>a</h1><h1>b</h1> -->'), 0);
});

test('versions catches a sentence-final version and refuses dates and IPs', () => {
  assert.deepEqual(versions('requires v0.42.3.'), ['v0.42.3'], 'a trailing full stop does not hide it');
  assert.deepEqual(versions('as of 0.42.3, we'), ['0.42.3']);
  assert.deepEqual(versions('built 2026.12.05'), [], 'a date is not a version');
  assert.deepEqual(versions('bound to 127.0.0.1'), [], 'an IPv4 address is not a version');
  assert.deepEqual(versions('1.2.3.4'), [], 'four components is not the three-component shape');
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

test('the component renders the split head, then drawer blocks, using the shared helpers', () => {
  const source = fs.readFileSync(COMPONENT, 'utf8');
  const headAt = source.indexOf('{@html parts.head}');
  const blocksAt = source.indexOf('{#each blocks as block}');
  assert.ok(headAt >= 0, 'DocsArticle must render the split head');
  assert.ok(blocksAt >= 0, 'DocsArticle must render the drawer blocks');
  assert.ok(headAt < blocksAt, 'the h1 must come before the folded body');
  assert.match(source, /import \{[^}]*\bdrawerBlocks\b[^}]*\bsplitArticle\b[^}]*\} from ['"]\$lib\/toc\.js['"]/);
  assert.match(source, /import \{[^}]*\boutlineFor\b[^}]*\} from ['"]\$lib\/toc\.js['"]/);
  assert.match(source, /import \{ drawerSections \} from ['"]\$lib\/site\.js['"]/);
  assert.match(source, /splitArticle\(pageData\.body\)/, 'component uses the tested splitter');
  assert.match(source, /drawerSections\[pageData\.slug\]/, 'the whitelist is keyed by the page slug');
  assert.match(source, /drawerBlocks\(parts\.rest, sections\)/, 'the rest of the body is what gets folded');
  assert.match(source, /outlineFor\(pageData\.body, sections\)/, 'the rail is derived from the whole body');
  assert.ok(!source.includes('tableOfContents('), 'the inline TOC helper is no longer used by the component');
  assert.ok(!source.includes('page-toc'), 'the inline TOC card is gone');
});

test('the head and the body are separate grid items, head before body', () => {
  const source = fs.readFileSync(COMPONENT, 'utf8');
  const headItem = source.indexOf('<div class="docs-head">');
  const headHtml = source.indexOf('{@html parts.head}');
  const bodyItem = source.indexOf('<div class="docs-body">');
  const blocks = source.indexOf('{#each blocks as block}');
  const footer = source.indexOf('<div class="docs-footer">');
  const rail = source.indexOf('<OutlineRail {outline} />');
  assert.ok(headItem >= 0, 'the h1 and its lede live in .docs-head');
  assert.ok(headHtml > headItem, 'the split head is rendered inside .docs-head');
  assert.ok(bodyItem > headHtml, '.docs-body opens after the head');
  assert.ok(blocks > bodyItem, 'the drawer blocks are the body, not the head');
  assert.ok(footer > blocks, 'the next-page footer stays in .docs-body');
  assert.ok(rail > footer, 'the rail is a sibling after the body item');
  assert.match(source, /<article class="content docs-grid"/, 'the grid is the article itself');
});

test('a drawer is <details data-anchor> with the heading in the summary and the body after it', () => {
  const source = fs.readFileSync(COMPONENT, 'utf8');
  assert.match(source, /<details class="drawer" data-anchor=\{block\.id\}>/);
  assert.match(source, /<summary class="drawer-summary">/);
  assert.match(source, /\{@html block\.headingHtml\}/, 'the original heading element is the summary');
  assert.match(source, /\{#each block\.methods as method\}/, 'one pill per inferred method');
  assert.match(source, /<span class="drawer-method">\{method\}<\/span>/);
  assert.match(source, /<div class="drawer-body">\{@html block\.bodyHtml\}<\/div>/);
  assert.match(source, /<OutlineRail \{outline\} \/>/, 'the rail is rendered in the right-hand column');
  assert.match(source, /class="content docs-grid"/, 'the article + rail grid wraps the page');
});

const CSS = path.join(ROOT, 'website/static/assets/site.css');

test('the docs grid names head/rail/body areas in all three layouts', () => {
  const source = fs.readFileSync(COMPONENT, 'utf8');
  assert.match(source, /class:has-rail=\{outline\.length > 0\}/, 'the grid is told when a rail exists');

  const css = fs.readFileSync(CSS, 'utf8');

  // Desktop without a rail: one column, head above body.
  const grid = /(?:^|\n)\.docs-grid \{([\s\S]*?)\}/.exec(css);
  assert.ok(grid, 'site.css must lay out .docs-grid');
  assert.match(grid[1], /grid-template-columns: minmax\(0, 1fr\);/, 'no rail: the article takes the full width');
  assert.match(grid[1], /grid-template-areas:\s*"head"\s*"body";/, 'no rail: head above body');
  assert.doesNotMatch(grid[1], /200px/, 'an empty rail column is never reserved');

  // Desktop with a rail: head/body left, rail spanning both rows on the right.
  const rail = /(?:^|\n)\.docs-grid\.has-rail \{([\s\S]*?)\}/.exec(css);
  assert.ok(rail, 'site.css must lay out .docs-grid.has-rail');
  assert.match(rail[1], /grid-template-columns: minmax\(0, 1fr\) 200px/, 'with a rail: article + 200px');
  assert.match(rail[1], /grid-template-areas:\s*"head rail"\s*"body rail";/, 'with a rail: it spans head and body');
  assert.match(rail[1], /column-gap: 40px/, 'the rail gutter only exists alongside the rail');

  // The named areas are wired to the three items.
  assert.match(css, /(?:^|\n)\.docs-head \{\s*grid-area: head;/, '.docs-head owns the head area');
  assert.match(css, /(?:^|\n)\.docs-body \{\s*grid-area: body;/, '.docs-body owns the body area');
  assert.match(css, /\.docs-grid > \.page-outline \{\s*grid-area: rail;/, 'OutlineRail owns the rail area');

  // Narrow: a single column whose row order is head, rail, body.
  const narrow = /@media \(max-width: 1080px\) \{([\s\S]*?)\n\}/.exec(css);
  assert.ok(narrow, 'a 1080px breakpoint exists');
  assert.match(narrow[1], /\.docs-grid\.has-rail \{[\s\S]*?grid-template-columns: minmax\(0, 1fr\);/, 'the rail folds under the article even with has-rail');
  assert.match(narrow[1], /grid-template-areas:\s*"head"\s*"rail"\s*"body";/, 'narrow order is head -> rail -> body');
  assert.doesNotMatch(css, /order: -1/, 'the order hack is gone; the areas carry the order');
});

test('drawer styles use the site tokens and cover focus and reduced motion', () => {
  const css = fs.readFileSync(CSS, 'utf8');
  for (const selector of ['.drawer-summary', '.drawer-body', '.drawer-method']) {
    assert.ok(css.includes(selector), `site.css must style ${selector}`);
  }
  const summary = /(?:^|\n)\.drawer-summary \{([\s\S]*?)\}/.exec(css);
  assert.ok(summary, 'the summary row is styled');
  assert.match(summary[1], /cursor: pointer/, 'the row reads as clickable');
  assert.ok(css.includes('list-style: none'), 'the native marker is replaced');
  assert.match(css, /\.drawer-summary:focus-visible/, 'the summary has a focus-visible treatment');
  assert.ok(css.includes(':focus-visible'), 'keyboard focus is visible');
  assert.ok(css.includes('prefers-reduced-motion'), 'motion respects the reader preference');
  assert.match(css, /\.drawer-method \{[\s\S]*?var\(--accent-soft\)[\s\S]*?var\(--accent\)/, 'the pill follows the accent tokens');
  assert.match(css, /\.drawer \{[\s\S]*?var\(--line\)[\s\S]*?var\(--base\)/, 'the drawer follows the line/base tokens');
});

test('the inline TOC card styles are gone', () => {
  const css = fs.readFileSync(CSS, 'utf8');
  assert.ok(!css.includes('.page-toc'), 'the inline card and its CSS were replaced by the rail');
});

// --- the linter's corpus-level invariants ------------------------------------
//
// The linter is a script, not a module: it reads the real content directory and
// exits. These two invariants are checked here as well so a failure names the
// page instead of only a FAIL line, and so the rules are held by a test that
// runs before the linter is wired into a gate.

test('every content .html is either a docs page or the route-level allowlist', () => {
  // A `.html` that `pages.json` never names is never rendered (pages.js resolves
  // a body by the entry's name), so it is a page the build does not have.
  // `landing` and `not-found` are route-level markup, not documented pages.
  const pages = JSON.parse(fs.readFileSync(path.join(CONTENT, 'pages.json'), 'utf8'));
  const named = new Set(pages.map((page) => `${page.name}.html`));
  const routeLevel = new Set(['landing.html', 'not-found.html']);
  for (const file of routeLevel) {
    assert.ok(fs.existsSync(path.join(CONTENT, file)), `${file} is route-level markup and must exist`);
  }
  const unlisted = fs
    .readdirSync(CONTENT)
    .filter((file) => file.endsWith('.html') && !named.has(file) && !routeLevel.has(file));
  assert.deepEqual(unlisted, [], 'a .html absent from pages.json is a page the build never renders');
});

test("the linter's version pattern is narrow: prose numbers are not versions", () => {
  // collections.html's first screen says "14 field types" and "Three collection
  // types"; its body carries v0.42.3 after the first <pre>. A version pattern
  // that widened to any dotted number, or a first screen that ran past <pre>,
  // would flag it. The page lints clean today, and must keep doing so.
  const run = spawnSync(process.execPath, [LINT, 'collections.html'], { cwd: ROOT, encoding: 'utf8' });
  assert.equal(run.status, 0, `lint exit ${run.status}\n${run.stderr}`);
  assert.ok(!/^FAIL/m.test(run.stderr), run.stderr);
});

// --- the real corpus --------------------------------------------------------

test('every docs body splits losslessly; no page puts its h1 in the TOC', () => {
  const pages = JSON.parse(fs.readFileSync(path.join(CONTENT, 'pages.json'), 'utf8'));
  assert.ok(pages.length > 0, 'pages.json names the documented pages');
  for (const page of pages) {
    const body = fs.readFileSync(path.join(CONTENT, `${page.name}.html`), 'utf8');
    // One title per page: more than one <h1> is a linter error, so the corpus
    // must not start out violating it.
    assert.equal(titleCount(body), 1, `${page.name}.html: exactly one <h1>`);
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

// --- drawers -----------------------------------------------------------------

const DRAWER_FIXTURE = `<h1 id="title">Title</h1>
<p>Lede.</p>
<h2 id="alpha">Alpha</h2>
<p>Alpha intro.</p>
<pre><code>GET /api/things</code></pre>
<h3 id="alpha-one">One</h3>
<p>One body.</p>
<h3 id="alpha-two">Two</h3>
<p>Two body.</p>
<h2 id="beta">Beta</h2>
<p>Beta intro.</p>
<pre><code>curl -s -X PATCH "http://127.0.0.1:8090/api/things/1" -d '{}'</code></pre>
<h3 id="beta-one">Beta one</h3>
<p>Beta one body.</p>
<h2 id="gamma">Gamma</h2>
<p>Gamma body.</p>`;

const reconstruct = (blocks) =>
  blocks.map((block) => (block.kind === 'html' ? block.html : block.headingHtml + block.bodyHtml)).join('');

test('drawerBlocks: a folded h2 swallows its own subsections into one drawer', () => {
  const blocks = drawerBlocks(DRAWER_FIXTURE, ['alpha']);
  const drawers = blocks.filter((block) => block.kind === 'drawer');
  assert.equal(drawers.length, 1);
  assert.equal(drawers[0].id, 'alpha');
  assert.equal(drawers[0].level, 2);
  assert.match(drawers[0].bodyHtml, /<h3 id="alpha-one">/);
  assert.match(drawers[0].bodyHtml, /Two body/);
  assert.ok(!drawers[0].bodyHtml.includes('Beta'), 'the drawer stops at the next h2');
});

test('drawerBlocks: a folded h3 splits its parent and leaves the siblings as prose', () => {
  const blocks = drawerBlocks(DRAWER_FIXTURE, ['beta-one']);
  const drawers = blocks.filter((block) => block.kind === 'drawer');
  assert.equal(drawers.length, 1);
  assert.equal(drawers[0].id, 'beta-one');
  assert.equal(drawers[0].level, 3);
  const raw = blocks.filter((block) => block.kind === 'html').map((block) => block.html).join('');
  assert.match(raw, /<h2 id="beta">/, 'the h2 stays in the article');
  assert.match(raw, /<h3 id="alpha-one">/, 'unfolded siblings stay in the article');
});

test('drawerBlocks: no whitelist, no drawers, and the body is untouched', () => {
  const blocks = drawerBlocks(DRAWER_FIXTURE);
  assert.equal(blocks.length, 1);
  assert.equal(blocks[0].html, DRAWER_FIXTURE);
  assert.deepEqual(drawerBlocks(''), []);
  assert.deepEqual(drawerBlocks(undefined), []);
});

test('drawerBlocks: the blocks rebuild the body byte for byte', () => {
  assert.equal(reconstruct(drawerBlocks(DRAWER_FIXTURE, ['alpha'])), DRAWER_FIXTURE);
  assert.equal(reconstruct(drawerBlocks(DRAWER_FIXTURE, ['alpha', 'beta-one'])), DRAWER_FIXTURE);
  assert.equal(reconstruct(drawerBlocks(DRAWER_FIXTURE, ['missing'])), DRAWER_FIXTURE);
});

test('drawerBlocks: the summary keeps the original heading element, id and all', () => {
  const drawer = drawerBlocks(DRAWER_FIXTURE, ['alpha']).find((block) => block.kind === 'drawer');
  assert.equal(drawer.headingHtml, '<h2 id="alpha">Alpha</h2>');
  assert.equal(headings(drawer.headingHtml).length, 1, 'the heading is still a heading');
});

// --- the method badge --------------------------------------------------------

test('requestMethods: the three request shapes in the corpus', () => {
  assert.deepEqual(requestMethods('<pre><code>GET /api/collections/posts</code></pre>'), ['GET']);
  assert.deepEqual(
    requestMethods('<pre><code>curl -s -X PATCH "http://127.0.0.1:8090/api/x" \\\n  -d &#x27;{}&#x27;</code></pre>'),
    ['PATCH']
  );
  assert.deepEqual(
    requestMethods('<pre><code>curl -s "http://127.0.0.1:8090/api/collections?page=1"</code></pre>'),
    ['GET'],
    'a curl with no explicit method is a GET'
  );
});

test('requestMethods: a method named at the start of the section, not mid-sentence', () => {
  assert.deepEqual(requestMethods('<p>\n<code>GET</code> on the collection describes the login form.</p>'), ['GET']);
  assert.deepEqual(
    requestMethods('<p>These routes answer <code>404</code> for any method except <code>OPTIONS</code>, which CORS answers.</p>'),
    [],
    'a mid-sentence mention is not the section method'
  );
  assert.deepEqual(requestMethods('<p>No request example here.</p>'), []);
});

test('requestMethods: several methods come back in document order, deduplicated', () => {
  const html =
    '<pre><code>PATCH /api/x</code></pre><pre><code>DELETE /api/x</code></pre><pre><code>PATCH /api/x</code></pre>';
  assert.deepEqual(requestMethods(html), ['PATCH', 'DELETE']);
});

// --- the outline rail --------------------------------------------------------

test('outlineFor: a folded h2 is one entry and hides its children', () => {
  const outline = outlineFor(DRAWER_FIXTURE, ['alpha']);
  assert.deepEqual(
    outline.map((item) => item.id),
    ['alpha', 'beta', 'beta-one', 'gamma']
  );
  assert.equal(outline[0].folded, true);
  assert.equal(outline[1].folded, false);
});

test('outlineFor: a folded h3 is listed at its own level and marked', () => {
  const outline = outlineFor(DRAWER_FIXTURE, ['beta-one']);
  const entry = outline.find((item) => item.id === 'beta-one');
  assert.deepEqual(entry, { level: 3, id: 'beta-one', label: 'Beta one', folded: true });
  assert.deepEqual(
    outline.map((item) => item.id),
    ['alpha', 'alpha-one', 'alpha-two', 'beta', 'beta-one', 'gamma']
  );
});

test('outlineFor: under four entries there is no rail', () => {
  const small = '<h1 id="t">T</h1><h2 id="a">A</h2><h3 id="b">B</h3><h2 id="c">C</h2>';
  assert.equal(MIN_TOC_ENTRIES, 4);
  assert.deepEqual(outlineFor(small), []);
  assert.equal(outlineFor(DRAWER_FIXTURE).length, 6);
});

test('outlineFor: entries carry the rail labels, never raw markup', () => {
  const outline = outlineFor('<h1 id="t">T</h1><h2 id="a">Foo &amp; <code>Bar</code></h2><h2 id="b">B</h2><h2 id="c">C</h2><h2 id="d">D</h2>');
  assert.equal(outline[0].label, 'Foo & Bar');
});

// --- the whitelist -----------------------------------------------------------

const PAGES = [{ slug: 'alpha' }, { slug: 'beta' }];

test('drawerConfigProblems: a slug pages.json does not have', () => {
  const problems = drawerConfigProblems({ missing: ['x'] }, PAGES, {});
  assert.equal(problems.length, 1);
  assert.match(problems[0], /missing/);
  assert.match(problems[0], /pages\.json/);
});

test('drawerConfigProblems: an anchor that no longer exists', () => {
  const problems = drawerConfigProblems({ alpha: ['alpha', 'gone'] }, PAGES, { alpha: DRAWER_FIXTURE });
  assert.equal(problems.length, 1);
  assert.match(problems[0], /#gone is not a heading id/);
});

test('drawerConfigProblems: the same anchor twice, and a parent with its child', () => {
  const twice = drawerConfigProblems({ alpha: ['alpha', 'alpha'] }, PAGES, { alpha: DRAWER_FIXTURE });
  assert.equal(twice.length, 1);
  assert.match(twice[0], /listed twice/);

  const nested = drawerConfigProblems({ alpha: ['alpha', 'alpha-one'] }, PAGES, { alpha: DRAWER_FIXTURE });
  assert.equal(nested.length, 1);
  assert.match(nested[0], /#alpha-one is inside the folded #alpha/);
});

test('the real whitelist is valid against the real corpus', () => {
  const pages = JSON.parse(fs.readFileSync(path.join(CONTENT, 'pages.json'), 'utf8'));
  const bodies = Object.fromEntries(
    pages.map((page) => [page.slug, fs.readFileSync(path.join(CONTENT, `${page.name}.html`), 'utf8')])
  );
  assert.deepEqual(drawerConfigProblems(drawerSections, pages, bodies), []);
  assert.ok(Object.keys(drawerSections).length >= 10, 'the curated pages are listed');
});

test('every whitelisted page folds losslessly and each anchor becomes exactly one drawer', () => {
  const pages = JSON.parse(fs.readFileSync(path.join(CONTENT, 'pages.json'), 'utf8'));
  for (const [slug, anchors] of Object.entries(drawerSections)) {
    const page = pages.find((candidate) => candidate.slug === slug);
    assert.ok(page, `${slug} is a page`);
    const body = fs.readFileSync(path.join(CONTENT, `${page.name}.html`), 'utf8');
    const blocks = drawerBlocks(body, anchors);
    assert.equal(reconstruct(blocks), body, `${slug}: blocks rebuild the body`);
    const ids = blocks.filter((block) => block.kind === 'drawer').map((block) => block.id);
    assert.deepEqual(ids.sort(), [...anchors].sort(), `${slug}: every anchor is a drawer, once`);
    for (const entry of outlineFor(body, anchors)) {
      assert.ok(headings(body, ALL_LEVELS).some((heading) => heading.id === entry.id), `${slug}: outline entry #${entry.id} resolves`);
    }
  }
});

test('the method badge on the real pages is the one their examples show', () => {
  const body = (name) => fs.readFileSync(path.join(CONTENT, `${name}.html`), 'utf8');
  const drawers = (name) =>
    Object.fromEntries(
      drawerBlocks(body(name), drawerSections[name]).filter((block) => block.kind === 'drawer').map((block) => [block.id, block.methods])
    );
  const records = drawers('api-records');
  assert.deepEqual(records.list, ['GET']);
  assert.deepEqual(records.create, ['POST']);
  assert.deepEqual(records.update, ['PATCH']);
  assert.deepEqual(records.delete, ['DELETE']);
  assert.deepEqual(records.files, [], 'a group of upload variants has no single method');
  // `#authentication` is not a drawer at all (ADR 0010 D3: one explanation with
  // facets, not a set of items), so there is no badge to assert on it.
  assert.equal(records.authentication, undefined, 'a coherent explanation stays open');
  assert.deepEqual(drawers('rust-event-hooks').declaring, [], 'no method on a hooks page');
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