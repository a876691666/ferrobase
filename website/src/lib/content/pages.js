import meta from './pages.json';

// One map from file name to raw body, built by a glob instead of a hand-written
// `import bodyN` list. The old list had to be renumbered whenever a page was
// inserted, so adding one page meant editing two parallel orderings by hand.
// With the glob, a page is a `pages.json` entry plus an `.html` file — nothing
// to renumber, and nothing that can drift out of order.
const bodies = import.meta.glob('./*.html', { query: '?raw', import: 'default', eager: true });

export const pages = meta.map(({ name, ...page }) => {
  const body = bodies[`./${name}.html`];
  if (typeof body !== 'string') {
    throw new Error(
      `pages.json: entry "${page.slug || '(root)'}" names "${name}" but there is no ./${name}.html`
    );
  }
  return { ...page, body };
});

export const bySlug = Object.fromEntries(pages.map((p) => [p.slug, p]));