// "On this page" — the heading map for long docs pages.
//
// Derived from the rendered body rather than authored per page: the headings
// already exist and already carry ids (they are the link targets), so a second
// hand-maintained list would only drift out of date.
//
// This lives outside the Svelte component so it can be tested with plain node,
// without a build (see tools/site/test-toc.mjs). The build writes .svelte-kit/
// and build/, which parallel lanes cannot share.

// The opening block that stays with the title: paragraphs, the Quick Links list
// and one leading example, up to but never past the first heading.
// The opening block that stays with the title: the lede, the "when you'd use
// it" sentence and the Quick Links list — never a `<pre>`. An example can run
// for a hundred lines; dragging it above the TOC would push the map off the
// first screen, which is the whole point of having one.
const AT_A_GLANCE = /^(?:\s*(?:<p\b[^>]*>[\s\S]*?<\/p>|<ul\b[^>]*>[\s\S]*?<\/ul>))*/;

const HEADING = /<h([23])\b[^>]*\bid="([^"]+)"[^>]*>([\s\S]*?)<\/h\1>/g;

const ENTITIES = {
  '&amp;': '&',
  '&lt;': '<',
  '&gt;': '>',
  '&quot;': '"',
  '&#x27;': "'",
  '&ndash;': '\u2013',
  '&mdash;': '\u2014',
  '&nbsp;': ' '
};

// Under four entries a list is noise: the page is already scannable.
export const MIN_TOC_ENTRIES = 4;

/**
 * Headings that make up the TOC: `<h2 id>` / `<h3 id>` only, in document order.
 *
 * - `<h1>` is the page title, not an entry, so it is ignored.
 * - A heading without an id is skipped: it is not a link target, and a TOC entry
 *   that cannot jump anywhere is worse than no entry.
 * - Inner tags are stripped, then the entities the rendered HTML uses are
 *   decoded (`<code>Foo &amp; Bar</code>` -> `Foo & Bar`).
 * - Duplicate ids: the first occurrence wins and later ones are dropped. Heading
 *   ids are unique in the current corpus (checked across all 39 docs pages), and
 *   dropping repeats keeps the id-keyed render list in DocsArticle.svelte legal
 *   — Svelte throws on duplicate keys in a keyed #each.
 *
 * @param {string} html
 * @returns {{ level: number, id: string, label: string }[]}
 */
export function headings(html) {
  const source = typeof html === 'string' ? html : '';
  const items = [];
  const seen = new Set();
  for (const match of source.matchAll(HEADING)) {
    let label = match[3].replace(/<[^>]+>/g, '');
    for (const [entity, char] of Object.entries(ENTITIES)) {
      label = label.split(entity).join(char);
    }
    label = label.trim();
    const id = match[2];
    if (!label || seen.has(id)) continue;
    seen.add(id);
    items.push({ level: Number(match[1]), id, label });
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