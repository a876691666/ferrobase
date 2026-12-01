# T00 — Add five missing extension capability pages

- **Status:** done (2026-12-01)
- **Blocked by:** none
- **Blocks:** T15

## Context

The docs have a PocketBase extension-surface table in `rust-overview`, but no pages for routing, templates, console commands, record operations or the record proxy. The current state must be stated honestly: unsupported in Rust, with alternatives and the planned work.

## Scope

- Add pages: `rust-routing`, `rust-templates`, `rust-console`, `rust-record-operations`, `rust-record-proxy` under `website/src/lib/content/`.
- Each page covers: PocketBase behavior, current Ferrobase status (unsupported/partial), closest alternative, and what would need to change.
- Add metadata in `pages.json`, regenerate `pages.js`, add nav entries in `Sidebar.svelte`/`Header.svelte`/`site.js`.
- Do not claim an API exists before the corresponding ticket lands.

## Validation

- `npm run site:build` → `checked 40 HTML pages: links, anchors and required files OK`.
- New pages linked from `rust-overview` and `docs/DOCS_PARITY.md`.
- Stale `Plugin` route comment corrected to say no route registry exists.

## Acceptance

- Five pages build and appear in navigation in the right section.
- Each page has a clear “Current status” callout and no fabricated API.
- `npm run site:build` and the link checker pass.

## Tests

- Site build + internal link check.

## Files

- `website/src/lib/content/rust-routing.html`
- `website/src/lib/content/rust-templates.html`
- `website/src/lib/content/rust-console.html`
- `website/src/lib/content/rust-record-operations.html`
- `website/src/lib/content/rust-record-proxy.html`
- `website/src/lib/content/pages.json`
- `website/src/lib/content/pages.js`
- `website/src/lib/site.js`
- `website/src/lib/components/Sidebar.svelte`
- `website/src/lib/components/Header.svelte`
