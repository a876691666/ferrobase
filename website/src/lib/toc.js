// "On this page" — the heading map for long docs pages.
//
// Derived from the rendered body rather than authored per page: the headings
// already exist and already carry ids (they are the link targets), so a second
// hand-maintained list would only drift out of date.
//
// This lives outside the Svelte component so it can be tested with plain node,
// without a build (see tools/site/test-toc.mjs). The build writes .svelte-kit/
// and build/, which parallel lanes cannot share.
//
// It is also the only heading extractor in the tooling: website/tools/prepare.mjs
// (the search index, reshaped to `{ t, a }`) and tools/site/lint-content.mjs
// (`--ids`) import `headings()` instead of keeping their own regex.

// The opening block that stays with the title: the lede, the "when you'd use
// it" sentence and the Quick Links list — never a `<pre>`. An example can run
// for a hundred lines; dragging it above the TOC would push the map off the
// first screen, which is the whole point of having one.
const AT_A_GLANCE = /^(?:\s*(?:<p\b[^>]*>[\s\S]*?<\/p>|<ul\b[^>]*>[\s\S]*?<\/ul>))*/;

// One extractor for every heading consumer: the TOC (levels 2-3), the linter's
// `--ids` inventory (1-6) and the search index (2-3, reshaped to { t, a } at the
// call site). A per-consumer regex used to live in tools/site/lint-content.mjs
// and website/tools/prepare.mjs; prepare's required `id` to be the first
// attribute, so `<h2 class="x" id="y">` silently vanished from the search index.
// Keep one pattern and let the level filter express the variation.
// `\sid` (not `\bid`) so `data-id="trap"` is never mistaken for an id;
// `["']` so a single-quoted attribute still parses; `i` so `<H2>` does too.
const HEADING =
  /<h([1-6])\b[^>]*?\sid\s*=\s*["']([^"']+)["'][^>]*>([\s\S]*?)<\/h\1\s*>/gi;

// `<h1>` opening tags, everywhere in the body, with or without an id. The TOC
// never lists them, but "how many titles does this page have" is still a
// property of the body, and the linter needs it without growing a heading
// pattern of its own.
const TITLES = /<h1\b/gi;

// A commented-out heading is not an anchor and a commented-out `<h1>` is not a
// second title. Both the TOC and the title count read through this, so a draft
// block park in a comment cannot leak into either.
const COMMENTS = /<!--[\s\S]*?-->/g;

// See `versions()` for what this does and does not match.
const VERSION = /(?<![\w.])v?\d+\.\d+\.\d+(?!\.?\d)/gi;

/**
 * The body with HTML comments removed.
 *
 * @param {string} html
 * @returns {string}
 */
export function stripComments(html) {
  return (typeof html === 'string' ? html : '').replace(COMMENTS, '');
}

const DEFAULT_LEVELS = [2, 3];

// The only entity table in the site tooling: the search index and the TOC both
// decode through it, so a label cannot read one way in the map and another way
// in search. Both spellings of the apostrophe are here on purpose — the old
// copies disagreed (`&#39;` vs `&#x27;`), which is exactly the drift this table
// removes. The rest are the entities the content corpus actually writes.
const ENTITIES = {
  '&amp;': '&',
  '&lt;': '<',
  '&gt;': '>',
  '&quot;': '"',
  '&#39;': "'",
  '&#x27;': "'",
  '&ndash;': '\u2013',
  '&mdash;': '\u2014',
  '&nbsp;': ' ',
  '&hellip;': '\u2026',
  '&rarr;': '\u2192',
  '&harr;': '\u2194',
  '&le;': '\u2264',
  '&ge;': '\u2265',
  '&times;': '\u00d7'
};

// One pass, never one pass per entity. The previous loop ran a `split().join()`
// per table entry, so a replacement was re-scanned by the passes after it:
// `&amp;lt;` (an entity written as text) decoded to `&lt;` on the `&amp;` pass and
// then to `<` on the `&lt;` pass, inventing markup the page never had. A single
// alternation matches each entity exactly once, and the inserted text is not
// re-scanned — so `&amp;lt;` stays `&lt;`. Longest key first is defensive only
// (no key here is a prefix of another); keys are escaped so the table cannot
// turn into a broken regex.
const ENTITY = new RegExp(
  Object.keys(ENTITIES)
    .sort((a, b) => b.length - a.length)
    .map((entity) => entity.replace(/[.*+?^${}()|[\]\\]/g, '\\$&'))
    .join('|'),
  'g'
);

/**
 * Decode the entities the content corpus actually writes, in one pass.
 *
 * Exported because a caller that needs to quote a heading (the linter's
 * "this heading has no id" message) would otherwise have to carry a second
 * table — which is how the three divergent copies started in the first place.
 *
 * @param {string} text
 * @returns {string}
 */
export function decodeEntities(text) {
  const source = typeof text === 'string' ? text : '';
  return source.replace(ENTITY, (entity) => ENTITIES[entity] ?? entity);
}

// Under four entries a list is noise: the page is already scannable.
export const MIN_TOC_ENTRIES = 4;

/**
 * How many page titles does this body carry?
 *
 * Deliberately separate from `headings()`: a title is `<h1>API Health</h1>`
 * without an id on many pages, and `headings()` skips id-less headings because
 * they cannot be link targets. The linter still needs to count titles (one per
 * page; more is an error), and it must ask here rather than carry a heading
 * pattern of its own. This replaced a boolean `hasTitle()` helper: one question,
 * one answer, and the linter's "exactly one" rule needs the count anyway.
 *
 * @param {string} html
 * @returns {number}
 */
export function titleCount(html) {
  return stripComments(html).match(TITLES)?.length ?? 0;
}

/**
 * Headings in document order, filtered by level.
 *
 * One extractor serves every consumer; `levels` is the only variation:
 *
 * - `[2, 3]` (default) is the TOC, and the search index mirrors it. `<h1>` is
 *   the page title, not an entry, and deeper levels are sub-detail.
 * - `[1, 2, 3, 4, 5, 6]` is the full outline — the linter's `--ids` inventory.
 *
 * - A heading without an id is skipped at every level: it is not a link target,
 *   and a TOC entry that cannot jump anywhere is worse than no entry. The id may
 *   sit anywhere in the opening tag after a space (`<h2 class="x" id="y">`), in
 *   either quote style; `data-id` is not an id.
 * - Inner tags are stripped, then the entities the rendered HTML uses are
 *   decoded in a single pass (`<code>Foo &amp; Bar</code>` -> `Foo & Bar`),
 *   including both `&#39;` and `&#x27;`. A single pass matters for escaped
 *   entity text: `&amp;lt;` decodes to the literal `&lt;`, not to `<`.
 * - Duplicate ids: the first occurrence wins and later ones are dropped. Heading
 *   ids are unique in the current corpus (checked across every docs page in
 *   pages.json), and dropping repeats keeps the id-keyed render list in
 *   DocsArticle.svelte legal — Svelte throws on duplicate keys in a keyed #each.
 *
 * @param {string} html
 * @param {number[]} [levels] heading levels to include, e.g. `[2, 3]`
 * @returns {{ level: number, id: string, label: string }[]}
 */
export function headings(html, levels = DEFAULT_LEVELS) {
  const source = stripComments(html);
  const allowed = new Set(levels);
  const items = [];
  const seen = new Set();
  for (const match of source.matchAll(HEADING)) {
    const level = Number(match[1]);
    if (!allowed.has(level)) continue;
    let label = decodeEntities(match[3].replace(/<[^>]+>/g, ''));
    // Collapse the source's line breaks: a heading wrapped across lines would
    // otherwise put a newline into the label, which reads fine in the page but
    // lands verbatim in the search index JSON.
    label = label.replace(/\s+/g, ' ').trim();
    const id = match[2];
    if (!label || seen.has(id)) continue;
    seen.add(id);
    items.push({ level, id, label });
  }
  return items;
}

/**
 * Lines in a body, with `wc -l` semantics: count the newlines.
 *
 * Matching the shell on purpose — every reported count can be checked with
 * `wc -l file`. A file whose last line has no trailing newline counts one less
 * than an editor shows, and that is the number both tools agree on.
 *
 * @param {string} html
 * @returns {number}
 */
export function lineCount(html) {
  return (typeof html === 'string' ? html.match(/\n/g) : null)?.length ?? 0;
}

/**
 * The first screen: what a reader sees before scrolling.
 *
 * That is everything before the first example. On a page with no example the
 * intro still ends at its first section, so the slice stops at the first `<h2>`
 * rather than swallowing the whole page — otherwise the "no version number on
 * the first screen, move it to a later section" rule would have no remedy at
 * all on such a page.
 *
 * @param {string} html
 * @returns {string}
 */
export function firstScreen(html) {
  const text = stripComments(html);
  const example = /<pre\b/i.exec(text);
  if (example) return text.slice(0, example.index);
  const section = /<h[2-6]\b/i.exec(text);
  return section ? text.slice(0, section.index) : text;
}

/**
 * Version numbers in a string.
 *
 * Shape is `v?MAJOR.MINOR.PATCH`. Three deliberate exclusions:
 * - a date (`2026.12.05`) has the same shape and is not a version;
 * - an IPv4 address (`127.0.0.1`) is four components, and the third-component
 *   lookahead rejects it;
 * - `v1.2` two-part shorthand is not matched at all, which is why the rule is
 *   about three-component version numbers only.
 *
 * A sentence-final version (`requires v0.42.3.`) DOES match: the trailing
 * lookahead only rejects a following digit or a following dotted digit, not a
 * full stop that ends the sentence.
 *
 * @param {string} text
 * @returns {string[]}
 */
export function versions(text) {
  const source = typeof text === 'string' ? text : '';
  const found = [];
  for (const match of source.matchAll(VERSION)) {
    if (/^\d{4}\.\d{2}\.\d{2}$/.test(match[0])) continue;
    found.push(match[0]);
  }
  return found;
}

/**
 * Split an article body so the page title *and* its opening block render above
 * the TOC, and everything after renders below it.
 *
 * Why the opening block travels with the title: the at-a-glance header (the
 * `lede` definition, the optional "when you'd reach for it" sentence and the
 * Quick Links block) is the page's own introduction. A TOC wedged between the
 * title and that introduction makes the reader scroll past navigation to find
 * out what the page is. Pages that open with a runnable example instead of a
 * lede keep that example up top too — for those pages the example *is* the
 * introduction.
 *
 * - one `<h1>`: `head` is the title plus the leading `<p>`/`<ul>` block that
 *   follows it, `rest` is everything from the first heading on.
 * - two `<h1>`s: only the first one (and its opening block) is `head`; the
 *   second stays in `rest`, exactly where the author put it.
 * - no `<h1>`: `head` is empty and `rest` is the whole body, so a body without a
 *   title still renders.
 *
 * @param {string} body
 * @returns {{ head: string, rest: string }}
 */
export function splitArticle(body) {
  const html = typeof body === 'string' ? body : '';
  const close = /<\/h1\s*>/i.exec(html);
  if (!close) return { head: '', rest: html };
  const title = html.slice(0, close.index + close[0].length);
  const after = html.slice(close.index + close[0].length);
  const opening = AT_A_GLANCE.exec(after)[0];
  return { head: title + opening, rest: after.slice(opening.length) };
}

/**
 * The TOC entries to render: `headings(html)`, or nothing under the threshold.
 *
 * @param {string} html
 * @returns {{ level: number, id: string, label: string }[]}
 */
export function tableOfContents(html) {
  const found = headings(html);
  return found.length >= MIN_TOC_ENTRIES ? found : [];
}

// ---------------------------------------------------------------- outline & drawers
//
// The docs layout carries two derived structures on top of the same headings:
// the outline rail (the fixed right column) and the drawers (whitelisted
// sections collapsed into <details>). Both are derived at render time from the
// body's own headings; `content/*.html` stays the only authored source, so the
// twelve writing rules and the three metrics that read the source keep their
// numbers.

const OUTLINE_LEVELS = [2, 3];
const DRAWER_LEVELS = [2, 3];

// The methods a docs request example can actually show. `PURGE`, `TRACE` and
// friends are not used by the corpus, and adding them would only widen the
// false-positive surface of the prose hint below.
const METHODS = ['GET', 'POST', 'PUT', 'PATCH', 'DELETE', 'HEAD', 'OPTIONS'];
const METHOD = METHODS.join('|');

// `METHOD /api/…` or `METHOD https://…/api/…` at the start of a <pre> line.
// The path is required: a JSON body line that happens to start with a method
// word is not a request.
const REQUEST_LINE = new RegExp(`^\\s*(${METHOD})\\s+(\\S+)`, 'i');
const CURL_METHOD = new RegExp(`(?:-X|--request)\\s+(${METHOD})\\b`, 'i');
// A section that names its method in prose before the example, e.g.
// `<code>GET</code> on the collection …`. Anchored at the start of the section
// so a mid-sentence mention (`…except <code>OPTIONS</code>, which CORS
// answers`) is not mistaken for the section's own method.
const INTRO_METHOD = new RegExp(`^\\s*(?:<p\\b[^>]*>\\s*)?<code>(${METHOD})</code>`, 'i');

function labelOf(inner) {
  return decodeEntities(String(inner).replace(/<[^>]+>/g, '')).replace(/\s+/g, ' ').trim();
}

/**
 * Every heading with its span.
 *
 * `end` is the start of the next heading at the same or a shallower level, so a
 * span covers its own subsections. That is what makes one folded `h2` swallow
 * its `h3`s while a folded `h3` stops at its next sibling.
 *
 * @param {string} html
 * @returns {{ level: number, id: string, label: string, start: number, end: number, headingEnd: number, headingHtml: string }[]}
 */
function headingSpans(html) {
  const source = typeof html === 'string' ? html : '';
  const found = [...source.matchAll(HEADING)].map((match) => ({
    level: Number(match[1]),
    id: match[2],
    label: labelOf(match[3]),
    start: match.index,
    headingEnd: match.index + match[0].length,
    headingHtml: match[0]
  }));
  return found.map((heading, index) => {
    let end = source.length;
    for (let i = index + 1; i < found.length; i++) {
      if (found[i].level <= heading.level) {
        end = found[i].start;
        break;
      }
    }
    return { ...heading, end };
  });
}

/**
 * Sections nested directly inside `parent`: a heading deeper than the parent
 * whose start sits between the parent's heading and its end.
 *
 * @param {ReturnType<typeof headingSpans>} spans
 * @param {{ level: number, start: number, end: number }} parent
 * @returns {ReturnType<typeof headingSpans>}
 */
function childSpansOf(spans, parent) {
  return spans.filter(
    (span) => span.level > parent.level && span.start > parent.start && span.start < parent.end
  );
}

/**
 * The nearest section that encloses `child`, if any.
 *
 * @param {ReturnType<typeof headingSpans>} spans
 * @param {{ level: number, start: number }} child
 * @returns {ReturnType<typeof headingSpans>[number] | undefined}
 */
function parentSpanOf(spans, child) {
  return spans.find(
    (span) => span.level < child.level && span.start < child.start && child.start < span.end
  );
}

/**
 * The section's own content: everything after its heading up to its first
 * subsection. A folded `h2`'s badge describes the examples it owns, not the
 * ones inside its `h3`s — that is why `#list` says GET while `#authentication`
 * (whose only request example sits under a child `h3`) says nothing.
 *
 * @param {string} html
 * @param {{ headingEnd: number, end: number }} span
 * @returns {string}
 */
function ownSectionContent(html, span) {
  const rest = html.slice(span.headingEnd, span.end);
  const nested = /<h[1-6]\b/i.exec(rest);
  return nested ? rest.slice(0, nested.index) : rest;
}

/**
 * HTTP methods a section's request examples show, in document order.
 *
 * Recognises the three shapes the content corpus writes:
 *
 * - `GET /api/…` (a request line inside a `<pre>`);
 * - `curl … -X PATCH …` / `curl … --request PATCH …`;
 * - `curl "http://…/api/…"` with no explicit method, which is a GET.
 *
 * and, only when none of those match, a method named in the section's opening
 * sentence (`<code>GET</code> on the collection …`). The result is a set: a
 * drawer that shows two methods gets two pills, and a drawer whose examples
 * cannot be read gets none rather than a guess.
 *
 * @param {string} html the section's own content (heading excluded)
 * @returns {string[]}
 */
export function requestMethods(html) {
  const source = typeof html === 'string' ? html : '';
  const found = [];
  const add = (method) => {
    const upper = String(method).toUpperCase();
    if (!found.includes(upper)) found.push(upper);
  };

  for (const block of source.matchAll(/<pre\b[^>]*>([\s\S]*?)<\/pre>/gi)) {
    const text = decodeEntities(block[1].replace(/<[^>]+>/g, ''));
    for (const line of text.split('\n')) {
      const request = REQUEST_LINE.exec(line);
      if (request && request[2].includes('/')) add(request[1]);
      const curl = CURL_METHOD.exec(line);
      if (curl) add(curl[1]);
      if (/\bcurl\b/i.test(line) && /\/api\//.test(line) && !CURL_METHOD.test(line)) add('GET');
    }
  }

  if (found.length === 0) {
    const intro = source.split(/<pre\b/i)[0];
    const hint = INTRO_METHOD.exec(intro);
    if (hint) add(hint[1]);
  }
  return found;
}

/**
 * Split a body into render blocks: raw HTML where nothing is folded, and a
 * drawer per whitelisted section.
 *
 * A drawer keeps the original heading element as its summary rather than a
 * copy, so the id remains the link target, `headings()` still sees it, and the
 * search index built in `tools/prepare.mjs` needs no change. The heading and
 * body are returned separately because the component puts the heading inside
 * `<summary>` and the rest inside the drawer body.
 *
 * Reconstructing `blocks` (raw HTML plus every `headingHtml` + `bodyHtml`, in
 * order) yields the input body byte for byte; the corpus test asserts that.
 *
 * @param {string} html
 * @param {Iterable<string>} [foldedIds]
 * @returns {({ kind: 'html', html: string } | { kind: 'drawer', id: string, level: number, label: string, headingHtml: string, bodyHtml: string, methods: string[] })[]}
 */
export function drawerBlocks(html, foldedIds = []) {
  const source = typeof html === 'string' ? html : '';
  const folded = new Set(foldedIds ?? []);
  const spans = headingSpans(source);
  const blocks = [];
  let cursor = 0;
  let buffer = '';

  const flush = () => {
    if (buffer) blocks.push({ kind: 'html', html: buffer });
    buffer = '';
  };
  const pushDrawer = (span) => {
    if (span.start > cursor) buffer += source.slice(cursor, span.start);
    flush();
    blocks.push({
      kind: 'drawer',
      id: span.id,
      level: span.level,
      label: span.label,
      headingHtml: span.headingHtml,
      bodyHtml: source.slice(span.headingEnd, span.end),
      methods: requestMethods(ownSectionContent(source, span))
    });
    cursor = span.end;
  };

  for (const section of spans.filter((span) => span.level === 2)) {
    if (folded.has(section.id)) {
      pushDrawer(section);
      continue;
    }
    for (const item of childSpansOf(spans, section)) {
      // Only h3 fold points exist: a folded h2 is handled above and takes its
      // subsections with it, so anything deeper is body text.
      if (item.level === 3 && folded.has(item.id)) pushDrawer(item);
    }
  }

  if (cursor < source.length) buffer += source.slice(cursor);
  flush();
  return blocks;
}

/**
 * Outline entries for the rail.
 *
 * A folded section appears as one entry at its own level and its children are
 * not listed: the rail mirrors what the page shows, and a link to a heading
 * inside a closed drawer would land on a closed row. Unfolded `h2`s list their
 * `h3`s normally. Under four entries there is no rail, on the same threshold
 * the inline TOC used.
 *
 * @param {string} html
 * @param {Iterable<string>} [foldedIds]
 * @returns {{ level: number, id: string, label: string, folded: boolean }[]}
 */
export function outlineFor(html, foldedIds = []) {
  const source = typeof html === 'string' ? html : '';
  const folded = new Set(foldedIds ?? []);
  const spans = headingSpans(source).filter((span) => OUTLINE_LEVELS.includes(span.level));
  const entries = [];
  const seen = new Set();
  let skipUntil = -1;

  for (const span of spans) {
    if (span.start < skipUntil) continue;
    if (seen.has(span.id)) continue;
    seen.add(span.id);
    const isFolded = folded.has(span.id);
    entries.push({ level: span.level, id: span.id, label: span.label, folded: isFolded });
    if (span.level === 2 && isFolded) skipUntil = span.end;
  }

  return entries.length >= MIN_TOC_ENTRIES ? entries : [];
}

/**
 * Problems in the drawer whitelist, as human-readable strings.
 *
 * The whitelist is curated, so it can rot in four ways and each of them is
 * silent at build time: a page slug that `pages.json` does not have, an anchor
 * that no longer exists (the heading was renamed — the drawer silently never
 * renders), the same anchor twice, and a parent and child both folded (the
 * inner drawer can never be reached). The corpus test turns any of them into a
 * failing test.
 *
 * @param {Record<string, string[]>} sections
 * @param {{ slug: string }[]} pages `pages.json`
 * @param {Record<string, string>} bodies slug -> body HTML
 * @returns {string[]}
 */
export function drawerConfigProblems(sections = {}, pages = [], bodies = {}) {
  const known = new Set(pages.map((page) => page.slug));
  const problems = [];

  for (const [slug, anchors] of Object.entries(sections)) {
    if (!known.has(slug)) {
      problems.push(`drawerSections["${slug}"]: not a slug in pages.json`);
      continue;
    }
    const body = typeof bodies[slug] === 'string' ? bodies[slug] : '';
    const ids = new Set([...body.matchAll(HEADING)].map((match) => match[2]));
    const seen = new Set();

    for (const id of anchors) {
      if (seen.has(id)) problems.push(`drawerSections["${slug}"]: #${id} is listed twice`);
      seen.add(id);
      if (!ids.has(id)) problems.push(`drawerSections["${slug}"]: #${id} is not a heading id on that page`);
    }

    const spans = headingSpans(body).filter((span) => DRAWER_LEVELS.includes(span.level));
    for (const span of spans) {
      if (!seen.has(span.id)) continue;
      const parent = parentSpanOf(spans, span);
      if (parent && seen.has(parent.id)) {
        problems.push(`drawerSections["${slug}"]: #${span.id} is inside the folded #${parent.id}`);
      }
    }
  }

  return problems;
}