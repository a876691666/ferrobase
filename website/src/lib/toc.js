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
  /<h([1-6])\b[^>]*?\sid\s*=\s*["']([^"']+)["'][^>]*>([\s\S]*?)<\/h\1>/gi;

// The levels the TOC lists, and the ones the search index mirrors.
const TITLE = /<h1\b/i;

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

// Under four entries a list is noise: the page is already scannable.
export const MIN_TOC_ENTRIES = 4;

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
 *   decoded (`<code>Foo &amp; Bar</code>` -> `Foo & Bar`), including both
 *   `&#39;` and `&#x27;`.
 * - Duplicate ids: the first occurrence wins and later ones are dropped. Heading
 *   ids are unique in the current corpus (checked across every docs page in
 *   pages.json), and dropping repeats keeps the id-keyed render list in
 *   DocsArticle.svelte legal — Svelte throws on duplicate keys in a keyed #each.
 *
 * @param {string} html
 * @param {number[]} [levels] heading levels to include, e.g. `[2, 3]`
 * @returns {{ level: number, id: string, label: string }[]}
 */
/**
 * Does this body carry a page title at all?
 *
 * Deliberately separate from `headings()`: the title is `<h1>API Health</h1>`
 * without an id on many pages, and `headings()` skips id-less headings because
 * they cannot be link targets. The linter still needs to know the title exists,
 * and it must ask here rather than carry a fourth heading pattern of its own.
 *
 * @param {string} html
 * @returns {boolean}
 */
export function hasTitle(html) {
  return TITLE.test(typeof html === 'string' ? html : '');
}

export function headings(html, levels = DEFAULT_LEVELS) {
  const source = typeof html === 'string' ? html : '';
  const allowed = new Set(levels);
  const items = [];
  const seen = new Set();
  for (const match of source.matchAll(HEADING)) {
    const level = Number(match[1]);
    if (!allowed.has(level)) continue;
    let label = match[3].replace(/<[^>]+>/g, '');
    for (const [entity, char] of Object.entries(ENTITIES)) {
      label = label.split(entity).join(char);
    }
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