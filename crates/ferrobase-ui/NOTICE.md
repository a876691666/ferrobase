# Third-party notice — embedded admin UI

The files under `assets/ui/` are derived from the PocketBase superuser
dashboard build (`ui/dist`) from:

| | |
|---|---|
| Project | [PocketBase](https://github.com/pocketbase/pocketbase) |
| Version | v0.42.3 (`022d53e`) |
| Upstream path | `ui/dist/` (produced by `npm run build` in `ui/`) |
| Copied | 2026-11-30 |
| Branded | 2026-12-01 |
| Files | 97 |
| Bytes | 3,042,264 (≈ 2.9 MiB) |

The dashboard is **not a verbatim copy**: Ferrobase applies a brand layer to
the shipped bundle (visible strings, docs URLs, SDK examples, `ferrobase_auth`
storage key, logo/favicons and an inline light+dark theme). See
[`docs/branding.md`](../../docs/branding.md) for the scope, palette and upgrade
workflow. Do not edit these files by hand: re-copy them from the matching
upstream release, run `python3 scripts/brand-ui.py`, and re-apply the tracked
visual overrides (theme block, logos, favicons). Update the counts above if the
upstream inventory changes.

## PocketBase (dashboard source and build output)

The MIT License (MIT)
Copyright (c) 2022 - present, Gani Georgiev

Permission is hereby granted, free of charge, to any person obtaining a copy of this software
and associated documentation files (the "Software"), to deal in the Software without restriction,
including without limitation the rights to use, copy, modify, merge, publish, distribute,
sublicense, and/or sell copies of the Software, and to permit persons to whom the Software
is furnished to do so, subject to the following conditions:

The above copyright notice and this permission notice shall be included in all copies or
substantial portions of the Software.

THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR IMPLIED, INCLUDING
BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY, FITNESS FOR A PARTICULAR PURPOSE AND
NONINFRINGEMENT. IN NO EVENT SHALL THE AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM,
DAMAGES OR OTHER LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE SOFTWARE.

## Bundled browser libraries

`assets/ui/libs/` and `assets/ui/fonts/` contain third-party browser libraries
and fonts that PocketBase ships inside its UI build. Their original license
headers/READMEs are preserved in place:

| Component | Bundled at | License |
|---|---|---|
| TinyMCE (+ DOMPurify) | `libs/tinymce/` | MIT (see file header); DOMPurify: Apache-2.0 / MPL-2.0 |
| uPlot | `libs/uplot/` | MIT — <https://github.com/leeoniya/uPlot> |
| PrismJS | `libs/prism/` | MIT — <https://prismjs.com> |
| Shablon (PocketBase UI kit) | `libs/shablon/` | MIT (part of PocketBase) |
| IBM Plex Sans / Mono | `fonts/ibm-plex-*/` | SIL Open Font License 1.1 (see the bundled `README.md` in each folder) |
| Remix Icon | `fonts/remixicon/` | Apache License 2.0 (see the bundled `README.md`) |

The Rust code in this crate (`src/`) is Ferrobase's own work under the
workspace MIT license; the embedded assets remain under the licenses above.