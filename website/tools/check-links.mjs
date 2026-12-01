import fs from 'node:fs';
import path from 'node:path';
import { URL, fileURLToPath } from 'node:url';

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

if (issues.length) {
  console.error(issues.join('\n'));
  process.exit(1);
}
console.log(`checked ${pages.length} HTML pages: links, anchors and required files OK`);
