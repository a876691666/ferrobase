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
// SvelteKit client *runtime*, so drop the unused immutable chunks. A component
// `<style>` block (OutlineRail) still emits one hashed CSS file under
// `_app/immutable/assets/` and the prerendered HTML links it, so that one
// directory has to survive — deleting the whole `_app` breaks every docs page
// with a dangling `<link rel="stylesheet">`. `check-links.mjs` reads the
// difference: it fails the build when a linked asset is missing.
const immutable = path.join(build, '_app', 'immutable');
if (fs.existsSync(immutable)) {
  for (const entry of fs.readdirSync(immutable)) {
    if (entry === 'assets') continue;
    fs.rmSync(path.join(immutable, entry), { recursive: true, force: true });
  }
}

console.log('postbuild: 404.html written');
