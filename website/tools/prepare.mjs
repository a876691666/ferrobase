import fs from 'node:fs';
import path from 'node:path';

import { headings } from '../src/lib/toc.js';

const root = path.resolve(import.meta.dirname, '..');
const pages = JSON.parse(fs.readFileSync(path.join(root, 'src/lib/content/pages.json'), 'utf8'));
const siteUrl = 'https://a876691666.github.io/ferrobase';

const urls = [`${siteUrl}/`];
for (const p of pages) urls.push(`${siteUrl}/docs/${p.slug ? p.slug + '/' : ''}`);

const sitemap =
  '<?xml version="1.0" encoding="UTF-8"?>\n' +
  '<urlset xmlns="http://www.sitemaps.org/schemas/sitemap/0.9">\n' +
  urls.map((u) => `  <url><loc>${u}</loc></url>`).join('\n') +
  '\n</urlset>\n';
fs.writeFileSync(path.join(root, 'static/sitemap.xml'), sitemap);

// The search index and the "On this page" map are the same heading extraction in
// a different shape: `{ t, a }` is the historical FERROBASE_DOCS field names.
// Sharing headings() means a section the TOC lists is a section search can jump
// to, and a label reads the same in both places.
const index = pages.map((p) => {
  const html = fs.readFileSync(path.join(root, 'src/lib/content', `${p.name}.html`), 'utf8');
  const sections = headings(html).map(({ label, id }) => ({ t: label, a: id }));
  return { t: p.title, u: p.slug ? `docs/${p.slug}/` : 'docs/', s: sections };
});

fs.writeFileSync(
  path.join(root, 'static/assets/search-index.js'),
  `window.FERROBASE_DOCS = ${JSON.stringify(index)};\n`
);
console.log(`prepared ${pages.length} pages`);
