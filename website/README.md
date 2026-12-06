# Ferrobase website

SvelteKit app for <https://a876691666.github.io/ferrobase/>. It follows the
pocketbase.io layout and documentation taxonomy while keeping the Ferrobase
indigo/cream theme, logo and dark mode.

## Development

```bash
npm ci
npm run dev      # http://localhost:5173/ferrobase/
npm run build    # static output in build/
npm run preview
```

`npm run build` runs `tools/prepare.mjs` first (search index + sitemap), then
`vite build` with `@sveltejs/adapter-static`, then `tools/postbuild.mjs`, which
writes `build/404.html` for GitHub Pages and drops the unused SvelteKit client
runtime from `build/_app` while keeping `_app/immutable/assets/` (component
`<style>` blocks emit one hashed CSS file there).

## Content

- `src/lib/content/<slug>.html` — one file per docs page (raw HTML body).
- `src/lib/content/pages.json` — order, titles, descriptions and breadcrumbs.
- `src/lib/content/pages.js` — imports the bodies and exposes the ordered list.
- `src/lib/site.js` — repo/version constants, sidebar taxonomy, and the
  `drawerSections` whitelist of sections rendered as drawers.
- `src/lib/toc.js` — the heading extractor plus the derived outline
  (`outlineFor`) and drawer blocks (`drawerBlocks`); tested without a build.
- `src/lib/components/` — header, sidebar, footer, docs article and the
  right-hand `OutlineRail`.
- `src/routes/` — landing `/`, docs `/docs/`, docs pages `/docs/[slug]/`, 404.

The site is deployed under `/ferrobase/`; `kit.paths.base` in
`svelte.config.js` and the absolute links inside the content HTML assume that
path. Content links are absolute (`/ferrobase/docs/...`) because they are raw
HTML; Svelte components use `$app/paths` (`base`).

## Checks

`npm run build` also runs `tools/check-links.mjs`, which validates every
internal `href`/`src`, every heading anchor and the required `404.html`,
`sitemap.xml`, `robots.txt` and `.nojekyll` files in the static output.

`csr = false` in `src/routes/+layout.js` keeps the site server-rendered/static;
the only client JavaScript is `static/assets/app.js` — search, the landing SDK
tabs, and the docs navigation (drawer hash sync, anchor landing, outline
scroll-highlight). Drawers themselves are native `<details>`.
