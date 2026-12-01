# Dashboard branding

Ferrobase ships the PocketBase v0.42.3 admin dashboard as a pre-built Vite
bundle (no Svelte sources are vendored) and applies a Ferrobase brand layer on
top of it. The goal is visual identity, not a new dashboard: screens, routes,
caching and every dashboard→API call stay on the PocketBase contract.

| Light dashboard | Dark dashboard |
|---|---|
| ![Collections dashboard, light theme](assets/dashboard-light.png) | ![Collections dashboard, dark theme](assets/dashboard-dark.png) |

![Superuser login, light theme](assets/login-light.png)

## Inventory and changed bytes

The embedded tree is `crates/ferrobase-ui/assets/ui/`, served at `/_/` by
`ferrobase-ui`:

| | |
|---|---:|
| Files | **97** |
| Total size | **3,042,573 bytes** |
| `index.html` | **4,033 bytes** (upstream: 656 bytes) |
| Title | `<title>Ferrobase</title>` |

The asset count is unchanged from upstream (97 files), but the bytes are not:
the title, visible strings, docs links, logos, favicons and an inline theme
block all differ. SDK samples are exempt: they keep the published upstream
`pocketbase` identifiers (see [Publish gate](#publish-gate-package-name)). The
pre-branding "byte-identical UI" claim no longer applies; the dashboard API
contract is unchanged.

## Theme

The theme is an inline `<style id="ferrobase-theme">` block in `index.html`,
placed after the upstream stylesheet link. It overrides the dashboard's CSS
custom properties for the default/light (`:root`,
`[data-color-scheme="light"]`) and dark (`[data-color-scheme="dark"]`) schemes,
plus a small logo sizing rule. Keeping it inline makes the brand layer visible
in one diff and independent of the minified upstream CSS bundle.

### Palette tokens

| Token | Light | Dark |
|---|---|---|
| `--accentColor` | `#4f46e5` | `#8b84ff` |
| `--accentAlt1Color` | `#6058ea` | `#9d97ff` |
| `--accentAlt2Color` | `#7169ee` | `#aea9ff` |
| `--accentTxtColor` | `#fbf8f1` | `#171522` |
| `--accentTxtHintColor` | `rgba(251, 248, 241, 0.62)` | `rgba(23, 21, 34, 0.66)` |
| `--accentTxtDisabledColor` | `rgba(251, 248, 241, 0.44)` | `rgba(23, 21, 34, 0.48)` |
| `--surfaceColor` | `#fbf8f1` | `#17151f` |
| `--surfaceAlt1Color` | `#f5f0e5` | `#1f1c29` |
| `--surfaceAlt2Color` | `#ebe3d4` | `#292535` |
| `--surfaceAlt3Color` | `#ded3bf` | `#363043` |
| `--surfaceAlt4Color` | `#cec0a7` | `#453d55` |
| `--surfaceAlt5Color` | `#b8a78b` | `#574c69` |
| `--surfaceTxtColor` | `#252334` | `#f4ecde` |
| `--surfaceTxtHintColor` | `#6d6673` | `#b9afc2` |
| `--surfaceTxtDisabledColor` | `#9b938c` | `#857b90` |
| `--primaryColor` | `#312e81` | `#4f46e5` |
| `--primaryAlt1Color` | `#3d3a9e` | `#4338ca` |
| `--primaryAlt2Color` | `#4b48b8` | `#3730a3` |
| `--primaryTxtColor` | `#fbf8f1` | `#fbf8f1` |
| `--primaryTxtHintColor` | `rgba(251, 248, 241, 0.62)` | `rgba(244, 236, 222, 0.62)` |
| `--primaryTxtDisabledColor` | `rgba(251, 248, 241, 0.44)` | `rgba(244, 236, 222, 0.44)` |
| `--secondaryColor` | `#ebe3d4` | `#292535` |
| `--secondaryAlt1Color` | `#ded3bf` | `#363043` |
| `--secondaryAlt2Color` | `#cec0a7` | `#453d55` |
| `--secondaryTxtColor` | `#252334` | `#f4ecde` |
| `--secondaryTxtHintColor` | `#6d6673` | `#b9afc2` |
| `--secondaryTxtDisabledColor` | `#9b938c` | `#857b90` |
| `--infoColor` | `#2563eb` | `#60a5fa` |
| `--successColor` | `#0f766e` | `#34d399` |
| `--warningColor` | `#b45309` | `#fbbf24` |
| `--dangerColor` | `#be123c` | `#fb7185` |

The base surfaces are cream (`#fbf8f1`) in light mode and near-black plum
(`#17151f`) in dark mode; indigo (`#4f46e5` light, `#8b84ff` dark) is the
accent. Status colors keep their semantic roles but use separate light/dark
values.

## Logo concept

The mark is an **iron box with a cut-out “F”** (铁盒, “iron box”):

- `images/logo.svg` — 512×512 rounded indigo tile (`#4f46e5`) holding a
  two-part cream/ivory (`#f8f3e7`) box, with a deep-indigo (`#312e81`) seam
  and `F`, and four indigo bolt heads.
- `images/logo_white.svg` — the same box without the indigo tile, for dark or
  coloured surfaces; the seam and `F` use `#4f46e5`.
- `images/favicon.png` and `images/favicon_prod.png` — 40×40 RGBA PNG
  renderings of the tile mark.

The SVG/favicon set is tracked directly in the asset tree; there is no separate
source or design-spec file in this repository.

## Replacement scope and exceptions

| Area | Treatment |
|---|---|
| Visible product name | `PocketBase` → `Ferrobase` in `.html`/`.js`/`.css`/`.json`/`.svg` |
| Docs URLs | `https://pocketbase.io`, `https://ganigeorgiev.com/pocketbase` → `https://a876691666.github.io/ferrobase` |
| SDK examples | **exempt from rebranding**: JavaScript/Dart samples keep the published upstream `pocketbase` package (see [Publish gate](#publish-gate-package-name)) |
| Dashboard title | `<title>Ferrobase</title>` |
| Logo and favicons | iron-box “F” mark, light and white variants |
| Theme | indigo/cream tokens for light and dark |
| Browser auth record | SDK default `localStorage` key `pocketbase_auth` → `ferrobase_auth`; the dashboard superuser store remains `__pb_superusers__/<mount>` (no brand substring, so existing sessions keep working) |
| Wire/API contract | **unchanged**: routes, JSON envelopes, SSE, JWT, headers |
| On-disk contract | **unchanged**: `pb_data`, `storage/`, backups, `_migrations` |
| Upstream licence | **retained** in `crates/ferrobase-ui/NOTICE.md` |

Exceptions worth calling out:

- **`ferrobase_auth` only affects the SDK default store.** The dashboard's
  superuser auth store is explicitly keyed `__pb_superusers__/<mount>`; it is
  unchanged, so an existing browser session stays logged in. API tokens,
  superuser records and application data are untouched.
- **Upstream asset filenames are kept.** Only file contents change, so the
  existing `/_/assets/index-*.js` names and route behavior stay valid; the
  content hashes used for `ETag`/`Last-Modified` change naturally.
- **The rewrite script is textual only.** It does not generate the theme block,
  logo SVGs or favicons; those are tracked overrides that must be re-applied
  after pulling a new upstream build.
- **No API or data identifiers are rebranded.** `PB_CONNECT`, `/api/*`,
  `pb_data`, `pb_migrations`, `_params`, `_collections`, `_migrations` and JWT
  claim names keep their PocketBase values.

## Upgrade workflow

From the repository root, after copying a fresh upstream `ui/dist` into
`crates/ferrobase-ui/assets/ui/`:

```bash
# 1. Rewrite visible strings, docs URLs and the auth key; SDK sample imports
#    are restored to the published upstream `pocketbase` package.
npm run brand-ui
# prints: rebranded N file(s) under .../crates/ferrobase-ui/assets/ui

# 2. Re-apply the tracked visual overrides that the script does not generate:
#    - the inline #ferrobase-theme block in index.html
#    - images/logo.svg and images/logo_white.svg
#    - images/favicon.png and images/favicon_prod.png

# 3. Update the inventory expectations/notice if the upstream build changed:
#    - crates/ferrobase-ui/src/assets.rs (count + total bytes)
#    - crates/ferrobase-ui/NOTICE.md (provenance table)
```

Then verify:

```bash
cargo test -p ferrobase-ui
# or the full dashboard suite against a live server (one-time `npm install`
# in tests/playwright first):
npm run test:playwright
```

Checks that should pass: `Assets::count() == 97`,
`Assets::total_bytes() == 3_042_573`, `GET /_/` contains
`<title>Ferrobase</title>`, the SDK default store is `ferrobase_auth` (the dashboard superuser store keeps `__pb_superusers__/`), and Playwright
stays at **23/23**. The rewrite script is idempotent: a second run reports
`rebranded 0 file(s)`.

## Static site (GitHub Pages)

The project publishes **only a static site** at
`https://a876691666.github.io/ferrobase/`. There is no hosted demo, no demo
backend and no custom domain.

- Source: the SvelteKit app in `website/` (content in
  `website/src/lib/content/`, layouts/components in `website/src/lib/` and
  `website/src/routes/`, static assets in `website/static/`).
- Deploy: `.github/workflows/pages.yml` runs `npm ci` and
  `npm run build --prefix website`, then uploads `website/build` with
  `actions/upload-pages-artifact` and deploys via GitHub Pages.
- One-time repo setting: **Settings → Pages → Build and deployment → Source:
  GitHub Actions**.
- Dashboard links point at the relevant docs page (for example
  `.../docs/authentication/#mfa`) or at the Introduction anchors `#js-sdk`,
  `#dart-sdk` and `#auto-cancellation`. Update `PATH_MAP`/`LEGACY_ANCHORS` in
  `tools/brand-ui.mjs` when the docs taxonomy changes.
- If a custom domain is added later, add `website/static/CNAME` and update
  `SITE`/`DOCS` in `tools/brand-ui.mjs` plus `kit.paths.base` in
  `website/svelte.config.js`.

## Publish gate: package name

**Resolved 2026-12-01: do not publish a Ferrobase SDK.** Every example uses the
upstream `pocketbase` client, which is published on npm and pub.dev and exposes
the same API.

- The vendored dashboard samples in `crates/ferrobase-ui/assets/ui/` were
  restored to the upstream identifiers: `PocketBase` as the client class, the
  `pocketbase` package for both the JavaScript import and the Dart import, and
  the `pocketbase` install commands for npm and pub.
- `tools/brand-ui.mjs` applies an explicit `SDK_RESTORE` map **after** the
  blind `PocketBase`/`pocketbase` rename. SDK identifiers are exempt from
  rebranding because `ferrobase` is not published: a rebranded sample would
  document an import that cannot resolve. Restoring last keeps the script
  idempotent (`rebranded 0 file(s)` on a second run).
- `tools/check-sdk-package.mjs` enforces the rule in CI
  (`.github/workflows/ci.yml`), scanning `README.md`, `docs/`, `website/`,
  `crates/ferrobase-ui/assets/ui/` and the
  dashboard/Playwright READMEs.

The guard fails with `file:line` when an example does any of the following:

- imports from the bare package `ferrobase`, via an ES `from` clause or a
  CommonJS `require` call;
- imports a Dart package URI naming `ferrobase`;
- installs it with npm, or adds it with `dart pub add`;
- constructs the nonexistent `Ferrobase` SDK class (the `new` + `Ferrobase` +
  `(` form) in a code sample.

It deliberately ignores the project name, `ferrobase_auth`, and prose such as
"a separate ferrobase SDK package is not published".