import fs from 'node:fs';
import path from 'node:path';
import { URL, fileURLToPath } from 'node:url';

import { drawerSections } from '../src/lib/site.js';

const root = path.resolve(import.meta.dirname, '..');
const build = path.join(root, 'build');
const base = 'https://ferrobase.invalid/ferrobase/';
const ids = new Map();
const issues = [];

function fileFor(pathname) {
  let rel = pathname.startsWith('/ferrobase/') ? pathname.slice('/ferrobase/'.length) : pathname.slice(1);
  if (rel === '' || rel.endsWith('/')) rel += 'index.html';
  return path.join(build, rel);
}

function idsFor(file) {
  if (!ids.has(file)) ids.set(file, fs.readFileSync(file, 'utf8'));
  return ids.get(file);
}

const pages = [...(function walk(dir) {
  return fs.readdirSync(dir, { withFileTypes: true }).flatMap((entry) => {
    const full = path.join(dir, entry.name);
    return entry.isDirectory() ? walk(full) : full.endsWith('.html') ? [full] : [];
  });
})(build)];

for (const file of pages) {
  const rel = path.relative(build, file).split(path.sep).join('/');
  const url = new URL(rel.endsWith('index.html') ? rel.slice(0, -'index.html'.length) : rel, base);
  for (const match of fs.readFileSync(file, 'utf8').matchAll(/\b(href|src)="([^"]*)"/g)) {
    const raw = match[2];
    if (!raw || /^(https?:|mailto:|data:|javascript:)/.test(raw)) continue;
    const target = new URL(raw, url);
    if (!target.pathname.startsWith('/ferrobase/')) continue;
    const targetFile = fileFor(target.pathname);
    if (!fs.existsSync(targetFile)) {
      issues.push(`${rel}: missing ${raw} (${target.pathname})`);
      continue;
    }
    if (match[1] === 'href' && target.hash && targetFile.endsWith('.html')) {
      const id = decodeURIComponent(target.hash.slice(1));
      if (!new RegExp(`id="${id.replace(/[.*+?^${}()|[\]\\]/g, '\\$&')}"`).test(idsFor(targetFile))) {
        issues.push(`${rel}: missing anchor ${raw}`);
      }
    }
  }
}

for (const required of ['index.html', '404.html', 'docs/index.html', 'sitemap.xml', 'robots.txt', '.nojekyll']) {
  if (!fs.existsSync(path.join(build, required))) issues.push(`missing build/${required}`);
}

// The drawer whitelist and the rendered output are two halves of one contract:
// a whitelisted anchor that never became a <details data-anchor> is a page
// that silently lost its fold (a renamed heading, a config typo, a component
// that stopped consulting `drawerSections`). Checking it here means the build
// gate — not a browser session — proves the seam.
for (const [slug, anchors] of Object.entries(drawerSections)) {
  const file = path.join(build, 'docs', slug, 'index.html');
  if (!fs.existsSync(file)) {
    issues.push(`drawer whitelist: docs/${slug}/ is not in the build`);
    continue;
  }
  const html = idsFor(file);
  if (html.includes('class="page-toc"')) issues.push(`docs/${slug}/: the inline TOC card is back`);
  const rendered = [...html.matchAll(/<details class="drawer" data-anchor="([^"]+)"/g)].map((match) => match[1]);
  for (const anchor of anchors) {
    if (!rendered.includes(anchor)) issues.push(`docs/${slug}/: whitelisted #${anchor} is not a drawer in the build`);
  }
  const extra = rendered.filter((anchor) => !anchors.includes(anchor));
  if (extra.length) issues.push(`docs/${slug}/: drawers for non-whitelisted anchors: ${extra.join(', ')}`);
}

if (issues.length) {
  console.error(issues.join('\n'));
  process.exit(1);
}
console.log(`checked ${pages.length} HTML pages: links, anchors and required files OK`);
