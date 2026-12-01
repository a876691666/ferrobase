import fs from 'node:fs';
import path from 'node:path';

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

function strip(html) {
  return html
    .replace(/<[^>]+>/g, '')
    .replace(/&amp;/g, '&')
    .replace(/&lt;/g, '<')
    .replace(/&gt;/g, '>')
    .replace(/&quot;/g, '"')
    .replace(/&#39;/g, "'")
    .replace(/\s+/g, ' ')
    .trim();
}

const index = pages.map((p) => {
  const html = fs.readFileSync(path.join(root, 'src/lib/content', `${p.name}.html`), 'utf8');
  const sections = [];
  for (const m of html.matchAll(/<h([23]) id="([^"]+)"[^>]*>([\s\S]*?)<\/h\1>/g)) {
    sections.push({ t: strip(m[3]), a: m[2] });
  }
  return { t: p.title, u: p.slug ? `docs/${p.slug}/` : 'docs/', s: sections };
});

fs.writeFileSync(
  path.join(root, 'static/assets/search-index.js'),
  `window.FERROBASE_DOCS = ${JSON.stringify(index)};\n`
);
console.log(`prepared ${pages.length} pages`);
