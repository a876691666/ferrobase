# ADR 0004 — Reuse the PocketBase admin UI assets

## Status

Accepted (M0), implementation in M1.

## Context

PocketBase ships a 3.1 MB Vite-built admin UI (`ui/dist`) embedded in the Go
binary and served at `/_/`. It is a JavaScript browser application that talks to
the REST API. Rewriting it in Rust/WASM/Leptos would add months and would not
improve backend compatibility.

## Decision

Reuse `ui/dist` verbatim as static assets, embedded with `rust-embed` (or
`include_dir!`) and served at `/_/`, including:

- SPA fallback to `index.html`;
- long-cache immutable hashed assets, no-cache for `index.html`;
- `/api/health` and other API routes as usual;
- `extensions.js` / `extensions/` are **not** implemented (they are a JSVM
  feature); return `404` or an empty extension manifest.

The UI is the primary end-to-end acceptance test: if the dashboard works, the
API contract is broadly right.

## Consequences

- MIT-licensed assets; keep the upstream license notice.
- UI upgrades are a matter of copying a new `ui/dist`.
- No server-side JS runtime is introduced.

## Amendment (2026-12-01)

The decision to reuse the upstream dashboard stands, but the shipped bundle is
no longer verbatim. It carries a Ferrobase brand layer: visible strings, docs
URLs (https://a876691666.github.io/ferrobase), SDK example imports (`ferrobase`), the
`ferrobase_auth` browser storage key, the iron-box “F” logo/favicons and an
inline indigo/cream light+dark theme. Routes, screens and the API contract are
unchanged, so the dashboard remains the primary end-to-end acceptance test.

Upgrading is now: copy the new `ui/dist`, run `python3 scripts/brand-ui.py`,
re-apply the tracked visual overrides (theme block, logos, favicons), then run
the UI and Playwright suites. See [../branding.md](../branding.md).