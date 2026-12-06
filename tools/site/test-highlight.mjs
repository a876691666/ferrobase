#!/usr/bin/env node
// Browser test for the Rust code-block highlighting in website/src/app.html +
// website/static/assets/app.js (ADR 0011).
//
// Why this drives a real browser: the claim being tested is "what the DOM looks
// like after Prism has run", and no text assertion can see that. A string test
// over app.js would pass while the page rendered nothing, which is exactly the
// failure this file exists to catch.
//
// What is served, and why not `website/build`: the page under test is assembled
// from the *real* `website/src/app.html` (so the script order and the
// `data-manual` attribute are the ones the site ships) with the real
// `website/static/assets/*` files, including the vendored Prism, over a loopback
// HTTP server. The body is a fixture, not a built page, because the corpus
// annotation (`class="language-rust"` on 58 blocks) lands in a separate ticket
// and this test must not be red until then — and a `site:build` dependency
// would put a browser test behind the integration gate's build directory. See
// the lane report for the tradeoff.
//
// Playwright is resolved from `tests/playwright/node_modules` (the suite that
// owns the dependency, see tests/playwright/package.json), never re-installed
// here. `CHROMIUM_PATH` is honoured the same way tests/playwright does it.
//
// Usage: node tools/site/test-highlight.mjs
// Exit codes: 0 all pass, 1 a test failed, 2 Playwright or a source file is missing.

import assert from 'node:assert/strict';
import crypto from 'node:crypto';
import fs from 'node:fs';
import http from 'node:http';
import path from 'node:path';
import { createRequire } from 'node:module';
import { fileURLToPath } from 'node:url';
import vm from 'node:vm';

const HERE = path.dirname(fileURLToPath(import.meta.url));
const ROOT = path.resolve(HERE, '../..');
const APP_HTML = path.join(ROOT, 'website/src/app.html');
const STATIC = path.join(ROOT, 'website/static');
const ASSETS = path.join(STATIC, 'assets');
const APP_JS = path.join(ASSETS, 'app.js');
const SITE_CSS = path.join(ASSETS, 'site.css');

// --- sources ----------------------------------------------------------------

const appHtml = fs.readFileSync(APP_HTML, 'utf8');
const appJs = fs.readFileSync(APP_JS, 'utf8');
const siteCss = fs.readFileSync(SITE_CSS, 'utf8');

const tests = [];
const test = (name, fn) => tests.push({ name, fn });

// --- Playwright -------------------------------------------------------------

/**
 * `playwright` is a dev dependency of tests/playwright, not of the repo root, so
 * it is resolved through that package's own require path. A missing install is
 * a usage error (exit 2), never a silent skip: a browser test that quietly
 * passes on a machine without a browser is worse than no test.
 */
function loadPlaywright() {
  const candidates = [
    path.join(ROOT, 'tests/playwright/package.json'),
    path.join(ROOT, 'package.json'),
  ];
  for (const from of candidates) {
    if (!fs.existsSync(from)) continue;
    try {
      return createRequire(from)('playwright');
    } catch {
      // Try the next resolution root.
    }
  }
  console.error(
    [
      'highlight test: cannot resolve `playwright`.',
      '',
      '  Install the suite that owns it, once:',
      '    npm --prefix tests/playwright install',
      '    npm --prefix tests/playwright run install:browsers',
      '',
      '  Set CHROMIUM_PATH to reuse an existing Chrome for Testing binary.',
    ].join('\n')
  );
  process.exit(2);
}

for (const file of [APP_HTML, APP_JS, SITE_CSS, path.join(ASSETS, 'prism-core.min.js'), path.join(ASSETS, 'prism-rust.min.js')]) {
  if (!fs.existsSync(file)) {
    console.error(`highlight test: missing ${path.relative(ROOT, file)}`);
    process.exit(2);
  }
}

const { chromium } = loadPlaywright();

// --- fixture ----------------------------------------------------------------

// The block text is authored as plain Rust and escaped for the fixture, so the
// expected `textContent` is this exact string: any dropped character, collapsed
// indent or re-encoded entity is a visible string mismatch rather than a
// judgement call. It carries the four token families the design cares about
// (keyword, string, comment, attribute) plus entities that must survive
// (`&`, `<`, `>`), a raw byte string and a macro call.
const RUST = [
  'use ferrobase_core::{App, Config};',
  '',
  '/// Build the app, then log what it loaded.',
  '#[hook(name = "audit")]',
  'pub async fn boot(app: &App) -> Result<()> {',
  '    let label = "quoted \\"inner\\" & ampersand";',
  '    let bytes: Vec<u8> = b"raw <bytes>";',
  '    if bytes.len() > 0 {',
  '        println!("{} <{}>", label, bytes.len());',
  '    }',
  '    Ok(())',
  '}',
].join('\n');

const CURL = [
  '$ curl -X POST http://127.0.0.1:8090/api/collections/posts/records \\',
  '    -H "Content-Type: application/json" \\',
  '    -d \'{"title":"hello & goodbye"}\'',
].join('\n');

const escapeHtml = (text) =>
  text.replace(/&/g, '&amp;').replace(/</g, '&lt;').replace(/>/g, '&gt;');

const FIXTURE_BODY = `
    <main class="page-content">
      <h1 id="fixture">Highlight fixture</h1>
      <details class="drawer" data-anchor="fixture-drawer">
        <summary>Drawer</summary>
        <p id="drawer-target">Body</p>
      </details>
      <!-- .marked: an explicitly declared Rust block. -->
      <pre><code class="language-rust">${escapeHtml(RUST)}</code></pre>
      <!-- .twin: the same bytes with no language class. After highlighting its
           text must still equal .marked's, which is how "no character lost"
           is asserted without trusting a single capture. -->
      <pre><code>${escapeHtml(RUST)}</code></pre>
      <!-- .plain: a genuinely non-Rust block; must never gain a token. -->
      <pre><code>${escapeHtml(CURL)}</code></pre>
    </main>
    <script>
      // Snapshot the pre-highlight DOM. This inline script sits before the
      // asset scripts in app.html's body slot, so it runs before Prism does and
      // gives the test a byte-level "before" to compare the untouched blocks to.
      window.__before = Array.prototype.map.call(
        document.querySelectorAll(".page-content pre"),
        function (pre) { return pre.outerHTML; }
      );
    </script>`;

// The page under test is app.html itself: the SvelteKit placeholders are the
// only things a build would substitute, and only two of them matter here.
const PAGE = appHtml
  .replace('%sveltekit.head%', '')
  .replace('%sveltekit.body%', FIXTURE_BODY)
  .replaceAll('%sveltekit.assets%', '');

const MIME = {
  '.js': 'text/javascript; charset=utf-8',
  '.css': 'text/css; charset=utf-8',
  '.html': 'text/html; charset=utf-8',
  '.png': 'image/png',
  '.svg': 'image/svg+xml',
  '.woff2': 'font/woff2',
};

function startServer() {
  const server = http.createServer((request, response) => {
    const pathname = decodeURIComponent(new URL(request.url, 'http://127.0.0.1').pathname);
    if (pathname === '/' || pathname === '/index.html') {
      response.writeHead(200, { 'content-type': MIME['.html'] });
      response.end(PAGE);
      return;
    }
    // Everything else is a real file under website/static, so app.js, site.css
    // and both Prism builds are the shipped bytes.
    const file = path.join(STATIC, path.normalize(pathname));
    if (!file.startsWith(STATIC + path.sep) || !fs.existsSync(file) || fs.statSync(file).isDirectory()) {
      response.writeHead(404).end('not found');
      return;
    }
    response.writeHead(200, { 'content-type': MIME[path.extname(file)] || 'application/octet-stream' });
    response.end(fs.readFileSync(file));
  });
  return new Promise((resolve) => {
    server.listen(0, '127.0.0.1', () => {
      resolve({ server, origin: `http://127.0.0.1:${server.address().port}` });
    });
  });
}

/**
 * `server.close()` alone never resolves here: Chromium holds its keep-alive
 * connections open for a while after the last request, and close waits for
 * them. Dropping the sockets explicitly is what makes the test finish in
 * seconds instead of hanging until the browser process exits.
 */
function stopServer(server) {
  return new Promise((resolve) => {
    server.close(resolve);
    server.closeAllConnections();
  });
}

// In-page view of the three blocks the fixture created, in document order.
const PROBE = `(() => {
  const pres = Array.from(document.querySelectorAll('.page-content pre'));
  const [marked, twin, plain] = pres;
  const describe = (pre) => {
    const code = pre.querySelector('code');
    const tokens = Array.from(code.querySelectorAll('span.token'));
    return {
      preOuter: pre.outerHTML,
      text: code.textContent,
      tokenCount: tokens.length,
      tokenClasses: tokens.map((span) => span.className),
      elementChildrenAreTokens: Array.from(code.children).every(
        (child) => child.tagName === 'SPAN' && child.classList.contains('token')
      ),
      // A token *directly* inside a token is real: the Rust grammar nests a
      // string inside an attribute and punctuation inside a namespace.
      // Re-running Prism over already tokenised HTML would double every token
      // name instead, so the double-highlight check is on the class list, not
      // on the nesting depth.
      doubledClass: Array.from(code.querySelectorAll('span.token')).some(
        (span) => span.classList.length > 1 &&
          new Set(span.classList).size !== span.classList.length
      ),
      anySpan: code.querySelectorAll('span').length,
      preTabindex: pre.getAttribute('tabindex'),
    };
  };
  const probe = document.createElement('span');
  probe.style.color = 'var(--accent)';
  document.body.appendChild(probe);
  const accent = getComputedStyle(probe).color;
  probe.style.color = 'var(--success)';
  const success = getComputedStyle(probe).color;
  probe.style.color = 'var(--hint)';
  const hint = getComputedStyle(probe).color;
  probe.style.color = 'var(--warning)';
  const warning = getComputedStyle(probe).color;
  const tokenColor = (name) => {
    const span = marked.querySelector('span.token.' + name);
    return span ? getComputedStyle(span).color : null;
  };
  return {
    prismDefined: typeof window.Prism !== 'undefined',
    prismManual: typeof window.Prism !== 'undefined' && window.Prism.manual === true,
    rustGrammar: typeof window.Prism !== 'undefined' && !!(window.Prism.languages && window.Prism.languages.rust),
    before: window.__before,
    marked: describe(marked),
    twin: describe(twin),
    plain: describe(plain),
    theme: { accent, success, hint, warning },
    colors: {
      keyword: tokenColor('keyword'),
      string: tokenColor('string'),
      comment: tokenColor('comment'),
      attribute: tokenColor('attribute'),
      punctuation: tokenColor('punctuation'),
      number: tokenColor('number'),
    },
  };
})()`;

// --- static contract tests: the wiring app.html/app.js/site.css must keep ----

test('app.html loads prism core, then the rust grammar, then app.js', () => {
  const core = appHtml.indexOf('assets/prism-core.min.js');
  const rust = appHtml.indexOf('assets/prism-rust.min.js');
  const app = appHtml.indexOf('assets/app.js');
  const index = appHtml.indexOf('assets/search-index.js');
  assert.ok(core > 0, 'prism-core.min.js is not loaded from app.html');
  assert.ok(rust > core, 'the rust grammar must load after prism core (it extends Prism.languages)');
  assert.ok(app > rust, 'app.js calls Prism, so it must load after both Prism files');
  assert.ok(index > 0 && index < app, 'search-index.js must still load before app.js');
  // Both files go through SvelteKit's asset prefix, like every other asset.
  assert.match(appHtml, /src="%sveltekit\.assets%\/assets\/prism-core\.min\.js"/);
  assert.match(appHtml, /src="%sveltekit\.assets%\/assets\/prism-rust\.min\.js"/);
});

test('prism core is loaded with data-manual so app.js is the only trigger', () => {
  const tag = /<script[^>]*prism-core\.min\.js[^>]*>/.exec(appHtml)?.[0] ?? '';
  assert.match(tag, /\sdata-manual\b/);
  // Exactly one script tag carries it: the core build. A second one on the
  // grammar file would be harmless but says the author misread which script
  // reads the attribute, so it is asserted on purpose.
  const tagged = [...appHtml.matchAll(/<script\b[^>]*\bdata-manual\b[^>]*>/g)].map((m) => m[0]);
  assert.equal(tagged.length, 1, 'data-manual appears on more than one script tag');
  assert.match(tagged[0], /prism-core\.min\.js/);
});

test('app.js guards on a missing Prism instead of assuming it', () => {
  assert.match(appJs, /typeof window\.Prism === "undefined"/);
  assert.match(appJs, /window\.Prism\.highlightAllUnder\(document\)/);
  // The guard must come before the call, or a blocked script is a TypeError.
  assert.ok(
    appJs.indexOf('typeof window.Prism === "undefined"') <
      appJs.indexOf('highlightAllUnder(document)')
  );
});

// Every token name the vendored Rust grammar can emit, read back out of the
// grammar itself rather than kept in a list here: `#[hook]` is
// `token attribute attr-name`, and a bump that adds a name must fail this file
// instead of producing an invisible token on the site.
function grammarTokenNames() {
  const context = {};
  context.window = context;
  context.self = context;
  vm.createContext(context);
  for (const file of ['prism-core.min.js', 'prism-rust.min.js']) {
    vm.runInContext(fs.readFileSync(path.join(ASSETS, file), 'utf8'), context);
  }
  const grammar = context.Prism.languages.rust;
  const names = new Set();
  const walk = (node) => {
    for (const [name, rule] of Object.entries(node)) {
      if (['extend', 'insertBefore', 'DFS'].includes(name)) continue;
      names.add(name);
      for (const variant of [].concat(rule)) {
        if (!variant || typeof variant !== 'object') continue;
        for (const alias of [].concat(variant.alias || [])) names.add(alias);
        if (variant.inside) walk(variant.inside);
      }
    }
  };
  walk(grammar);
  return names;
}

// `rest` is grammar bookkeeping and is named as intentionally unstyled in the
// sheet: it inherits the code colour rather than being given one.
const UNSTYLED_TOKENS = new Set(['rest']);

test('site.css styles every token name the grammar can emit, with theme variables only', () => {
  const start = siteCss.indexOf('/* Syntax-highlighting tokens');
  const end = siteCss.indexOf('.table-wrap {', start);
  const block = start >= 0 && end > start ? siteCss.slice(start, end) : '';
  assert.ok(block.length > 0, 'no token rules found after the legacy .c/.p/.s/.k rules');

  // Legacy short names survive (the sheet has documented them since the start).
  for (const legacy of ['.page-content pre .c', '.page-content pre .p', '.page-content pre .s', '.page-content pre .k']) {
    assert.ok(block.includes(`${legacy},`), `${legacy} lost its rule`);
  }

  const emitted = grammarTokenNames();
  assert.ok(emitted.size >= 20, `only ${emitted.size} token names found in the grammar`);
  const missing = [...emitted].filter((name) => !UNSTYLED_TOKENS.has(name) && !block.includes(`.token.${name}`));
  assert.deepEqual(missing, [], `the grammar emits names site.css does not style: ${missing.join(', ')}`);

  // Every colour is a theme variable: a raw hex/rgb here would be a second
  // palette the dark-mode block cannot reach.
  const colours = [...block.matchAll(/color:\s*([^;]+);/g)].map((match) => match[1].trim());
  assert.ok(colours.length >= 5);
  for (const value of colours) {
    assert.match(value, /^var\(--[a-z-]+\)$/, `token colour ${value} is not a theme variable`);
  }
});

test('each vendored Prism file declares its version and matches it byte for byte', () => {
  for (const name of ['prism-core.min.js', 'prism-rust.min.js']) {
    const bytes = fs.readFileSync(path.join(ASSETS, name));
    const text = bytes.toString('utf8');
    const header = /^(?:\/\*!?[\s\S]*?\*\/\n)/.exec(text)?.[0];
    assert.ok(header, `${name} has no header comment`);
    assert.match(header, /PrismJS 1\.30\.0/);
    assert.match(header, /MIT/);
    const recorded = /upstream sha256 ([0-9a-f]{64})/.exec(header)?.[1];
    assert.ok(recorded, `${name} does not record the upstream digest`);
    const body = bytes.subarray(Buffer.byteLength(header));
    const actual = crypto.createHash('sha256').update(body).digest('hex');
    assert.equal(actual, recorded, `${name} body differs from the recorded upstream digest`);
  }
});

// --- browser tests ----------------------------------------------------------

async function withPage(run, options = {}) {
  const browser = await chromium.launch({
    executablePath: process.env.CHROMIUM_PATH || undefined,
  });
  try {
    const page = await browser.newPage();
    // Registered before navigation so a throw during parse is caught too, not
    // just one raised by a later click.
    const errors = [];
    page.on('pageerror', (error) => errors.push(String(error)));
    if (options.blockPrism) {
      await page.route('**/prism-*.js', (route) => route.abort());
    }
    const { server, origin } = await startServer();
    try {
      await page.goto(`${origin}/`, { waitUntil: 'load' });
      await run({ page, probe: await page.evaluate(PROBE), errors });
    } finally {
      await stopServer(server);
    }
  } finally {
    await browser.close();
  }
}

test('a language-rust block is tokenised into span.token elements', async () => {
  await withPage(({ probe }) => {
    assert.equal(probe.prismDefined, true, 'window.Prism is not defined');
    assert.equal(probe.rustGrammar, true, 'Prism.languages.rust is missing');
    assert.equal(probe.prismManual, true, 'data-manual did not take effect');
    assert.ok(probe.marked.tokenCount > 5, `only ${probe.marked.tokenCount} tokens`);
    assert.equal(probe.marked.elementChildrenAreTokens, true, 'a bare element child is not a token span');
    const classes = probe.marked.tokenClasses.join(' ');
    for (const token of ['keyword', 'string', 'comment', 'attribute', 'punctuation']) {
      assert.ok(new RegExp(`\\btoken ${token}\\b|\\b${token}\\b`).test(classes), `no token.${token} in output`);
    }
    // Prism running twice would re-tokenise the emitted spans, which shows up
    // as a repeated class name on one element (`token token keyword keyword`).
    assert.equal(probe.marked.doubledClass, false, 'Prism ran over its own output');
  });
});

test('highlighting preserves the code text exactly', async () => {
  await withPage(({ probe }) => {
    assert.equal(probe.marked.text, RUST, 'highlighted textContent differs from the source');
    assert.equal(probe.twin.text, RUST, 'the untouched twin lost text');
    assert.equal(probe.marked.text, probe.twin.text, 'highlighting changed the text it highlighted');
  });
});

test('blocks without a language class keep their exact DOM', async () => {
  await withPage(({ probe }) => {
    assert.equal(probe.twin.anySpan, 0, 'an unmarked block gained spans');
    assert.equal(probe.plain.anySpan, 0, 'a non-Rust block gained spans');
    assert.equal(probe.twin.preTabindex, null, 'Prism added tabindex to an unmarked <pre>');
    assert.equal(probe.plain.preTabindex, null, 'Prism added tabindex to a non-Rust <pre>');
    assert.equal(probe.twin.preOuter, probe.before[1], 'the unmarked block DOM changed');
    assert.equal(probe.plain.preOuter, probe.before[2], 'the non-Rust block DOM changed');
    assert.equal(probe.plain.text, CURL, 'the non-Rust block lost text');
  });
});

test('token colours resolve to the existing theme variables', async () => {
  await withPage(({ probe }) => {
    const { theme, colors } = probe;
    assert.equal(colors.keyword, theme.accent, 'keyword is not var(--accent)');
    assert.equal(colors.string, theme.success, 'string is not var(--success)');
    assert.equal(colors.comment, theme.hint, 'comment is not var(--hint)');
    assert.equal(colors.punctuation, theme.accent, 'punctuation is not var(--accent)');
    assert.equal(colors.attribute, theme.warning, 'attribute is not var(--warning)');
    assert.notEqual(colors.keyword, colors.string, 'keyword and string render the same colour');
  });
});

test('dark mode recolours tokens without a second palette', async () => {
  const browser = await chromium.launch({
    executablePath: process.env.CHROMIUM_PATH || undefined,
  });
  try {
    const page = await browser.newPage({ colorScheme: 'dark' });
    const { server, origin } = await startServer();
    try {
      await page.goto(`${origin}/`, { waitUntil: 'load' });
      const probe = await page.evaluate(PROBE);
      // --accent in the dark block is #8b84ff; --success is #34d399.
      assert.equal(probe.theme.accent, 'rgb(139, 132, 255)', 'dark theme did not apply');
      assert.equal(probe.colors.keyword, probe.theme.accent, 'keyword did not follow the dark theme');
      assert.equal(probe.colors.string, probe.theme.success, 'string did not follow the dark theme');
      assert.equal(probe.colors.attribute, probe.theme.warning, 'attribute did not follow the dark theme');
    } finally {
      await stopServer(server);
    }
  } finally {
    await browser.close();
  }
});

test('a blocked Prism degrades quietly and leaves the rest of app.js working', async () => {
  await withPage(
    async ({ page, probe, errors }) => {
      assert.equal(probe.prismDefined, false, 'Prism survived a blocked script');
      assert.equal(probe.marked.anySpan, 0, 'a block was tokenised without Prism');
      assert.equal(probe.marked.text, RUST, 'the block lost text when Prism was blocked');
      assert.equal(probe.marked.preTabindex, null, 'the block was touched without Prism');
      assert.deepEqual(errors, [], 'the missing engine surfaced as an uncaught page error');
      // The rest of app.js is untouched by the fallback: the drawer-to-anchor
      // behaviour still runs, which is the observable proof the page is alive.
      await page.click('details.drawer > summary');
      await page.waitForFunction(() => window.location.hash === '#fixture-drawer');
      assert.equal(await page.evaluate(() => document.querySelector('details.drawer').open), true);
    },
    { blockPrism: true }
  );
});

test('a highlighted block keeps horizontal scroll instead of wrapping', async () => {
  // Uses its own block inside a fixed-width box: the fixture's lines fit the
  // page, so wrapping would be invisible there. The design's claim is that a
  // long Rust chain scrolls rather than wraps, and that only has an observable
  // difference once the container is narrower than the line.
  const longLine =
    '    let x = app.collection("posts").records().filter(\'{a} = 1 && {b} = "two"\').sort("-created").limit(500).run().await?;';
  await withPage(async ({ page }) => {
    const measured = await page.evaluate((line) => {
      const host = document.createElement('div');
      host.className = 'page-content';
      host.style.width = '320px';
      const pre = document.createElement('pre');
      const code = document.createElement('code');
      code.className = 'language-rust';
      code.textContent = line;
      pre.appendChild(code);
      host.appendChild(pre);
      document.body.appendChild(host);
      window.Prism.highlightElement(code);
      const codeStyle = getComputedStyle(code);
      const preStyle = getComputedStyle(pre);
      const result = {
        tokens: code.querySelectorAll('span.token').length,
        text: code.textContent,
        whiteSpace: codeStyle.whiteSpace,
        overflowX: preStyle.overflowX,
        scrollsHorizontally: pre.scrollWidth > pre.clientWidth,
      };
      host.remove();
      return result;
    }, longLine);
    assert.ok(measured.tokens > 0, 'the long block produced no tokens');
    assert.equal(measured.text, longLine, 'the long block lost text');
    assert.equal(measured.whiteSpace, 'pre', 'highlighting changed white-space on the code element');
    assert.ok(['auto', 'scroll'].includes(measured.overflowX), `overflow-x is ${measured.overflowX}`);
    assert.equal(measured.scrollsHorizontally, true, 'the long line did not overflow its 320px box');
  });
});

test('every real Rust sample survives a round trip through the grammar', async () => {
  // The corpus is annotated by a separate ticket; this proves the engine the
  // annotation will rely on is lossless *before* that ticket runs, so a failure
  // here is never confused with a mis-authored class. Each `rust-*` page's
  // blocks are highlighted in the browser and their textContent compared with
  // the text the file declares.
  const contentDir = path.join(ROOT, 'website/src/lib/content');
  const pagesJson = JSON.parse(fs.readFileSync(path.join(contentDir, 'pages.json'), 'utf8'));
  const decode = (html) =>
    html
      .replace(/&lt;/g, '<')
      .replace(/&gt;/g, '>')
      .replace(/&quot;/g, '"')
      .replace(/&#39;/g, "'")
      .replace(/&amp;/g, '&');
  const samples = [];
  for (const page of pagesJson) {
    if (!page.name.startsWith('rust-')) continue;
    const html = fs.readFileSync(path.join(contentDir, `${page.name}.html`), 'utf8');
    for (const match of html.matchAll(/<pre><code(?: class="[^"]*")?>([\s\S]*?)<\/code><\/pre>/g)) {
      // Bare `<code>` only: a block that already carries markup is not a plain
      // code sample and is out of this test's scope.
      const inner = match[1];
      if (/<[a-z][^>]*>/i.test(inner)) continue;
      samples.push({ page: page.name, text: decode(inner) });
    }
  }
  assert.ok(samples.length >= 40, `only found ${samples.length} Rust samples to replay`);

  const browser = await chromium.launch({ executablePath: process.env.CHROMIUM_PATH || undefined });
  try {
    const page = await browser.newPage();
    const { server, origin } = await startServer();
    try {
      await page.goto(`${origin}/`, { waitUntil: 'load' });
      const results = await page.evaluate((items) => {
        const host = document.querySelector('.page-content');
        host.replaceChildren();
        return items.map((item) => {
          const pre = document.createElement('pre');
          const code = document.createElement('code');
          code.className = 'language-rust';
          code.textContent = item.text;
          pre.appendChild(code);
          host.appendChild(pre);
          window.Prism.highlightElement(code);
          return { text: code.textContent, tokens: code.querySelectorAll('span.token').length };
        });
      }, samples);
      const broken = results
        .map((result, index) => ({ result, sample: samples[index] }))
        .filter(({ result, sample }) => result.text !== sample.text);
      assert.equal(
        broken.length,
        0,
        `text changed in ${broken.length}/${samples.length} samples, first: ${broken[0]?.sample.page}`
      );
      // Token presence is only demanded of samples that actually look like
      // Rust: a `rust-*` page still contains shell and JSON examples, and
      // forcing the Rust grammar over those is the point of the text check
      // above, not a claim that they will tokenise.
      const looksRust = /\b(fn|impl|use|struct|enum|mod)\b|#\[/;
      const rustSamples = results.filter((result, index) => looksRust.test(samples[index].text));
      assert.ok(rustSamples.length >= 40, `only ${rustSamples.length} samples look like Rust`);
      const tokenless = rustSamples.filter((result) => result.tokens === 0);
      assert.equal(tokenless.length, 0, `${tokenless.length}/${rustSamples.length} Rust samples produced no tokens`);
    } finally {
      await stopServer(server);
    }
  } finally {
    await browser.close();
  }
});

test('the drawer behaviour works with highlighting enabled too', async () => {
  await withPage(async ({ page }) => {
    await page.click('details.drawer > summary');
    await page.waitForFunction(() => window.location.hash === '#fixture-drawer');
  });
});

// --- runner -----------------------------------------------------------------

let failed = 0;
for (const [index, { name, fn }] of tests.entries()) {
  try {
    await fn();
    console.log(`ok ${index + 1} - ${name}`);
  } catch (error) {
    failed += 1;
    console.log(`not ok ${index + 1} - ${name}`);
    console.log(
      String(error && error.message ? error.message : error)
        .split('\n')
        .map((line) => `  ${line}`)
        .join('\n')
    );
  }
}
console.log(`\n1..${tests.length}`);
console.log(failed === 0 ? `# all ${tests.length} tests passed` : `# ${failed} of ${tests.length} tests failed`);

process.exit(failed === 0 ? 0 : 1);
