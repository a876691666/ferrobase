import fs from 'node:fs';
import path from 'node:path';

const root = path.resolve(import.meta.dirname, '..');
const build = path.join(root, 'build');
const notFound = path.join(build, '404/index.html');
if (fs.existsSync(notFound)) {
  // GitHub Pages serves 404.html at the requested path, at any depth, so every
  // relative asset/link in the prerendered /404/ page is rewritten to the
  // absolute site root.
  const html = fs
    .readFileSync(notFound, 'utf8')
    .replace(/\b(href|src)="\.\.\//g, '$1="/ferrobase/')
    .replace(/data-base="\.\.\/"/g, 'data-base="/ferrobase/"');
  fs.writeFileSync(path.join(build, '404.html'), html);
}
// `csr = false` prerenders everything and the pages do not reference the
// SvelteKit client runtime, so drop the unused immutable chunks.
fs.rmSync(path.join(build, '_app'), { recursive: true, force: true });

console.log('postbuild: 404.html written');
