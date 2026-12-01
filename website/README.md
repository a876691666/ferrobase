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
`vite build` with `@sveltejs/adapter-static`, then `tools/postbuild.mjs` which
copies `build/404/index.html` to `build/404.html` for GitHub Pages.

## Content

- `src/lib/content/<slug>.html` — one file per docs page (raw HTML body).
- `src/lib/content/pages.json` — order, titles, descriptions and breadcrumbs.
- `src/lib/content/pages.js` — imports the bodies and exposes the ordered list.
- `src/lib/site.js` — repo/version constants and sidebar taxonomy.
- `src/lib/components/` — header, sidebar, footer, docs article.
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
the only client JavaScript is `static/assets/app.js` for search and the landing
SDK tabs.
