# Third-party notices

Ferrobase is an independent, PocketBase-compatible implementation. It is not
affiliated with, endorsed by, or sponsored by PocketBase or its author. The
PocketBase name is used only to describe compatibility.

Ferrobase's own code is MIT-licensed (see [`LICENSE`](LICENSE)). The following
third-party works are included in, or substantially reproduced by, this
repository and its binary artifacts. Their notices must be retained in source
and binary distributions.

## PocketBase

Ferrobase's Go-to-Rust port follows the behavior, SQL schema, API contracts and
data layout of PocketBase v0.42.3. The embedded admin dashboard is derived from
PocketBase's built `ui/dist`, and `crates/ferrobase-core/assets/types.d.ts` is a
verbatim copy of PocketBase's generated declarations. See
[`crates/ferrobase-ui/NOTICE.md`](crates/ferrobase-ui/NOTICE.md) and
[`crates/ferrobase-core/NOTICE.md`](crates/ferrobase-core/NOTICE.md) for the
inventory and modification notes.

```text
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
```

## Bundled browser libraries and fonts

The embedded dashboard includes third-party browser libraries and fonts that
PocketBase ships inside its UI build. Their original license headers/READMEs
are preserved under `crates/ferrobase-ui/assets/ui/libs/` and
`crates/ferrobase-ui/assets/ui/fonts/`:

| Component | License |
|---|---|
| TinyMCE + DOMPurify | MIT; DOMPurify: Apache-2.0 / MPL-2.0 |
| uPlot | MIT |
| PrismJS | MIT |
| Shablon | MIT (part of PocketBase) |
| IBM Plex Sans / Mono | SIL Open Font License 1.1 |
| Remix Icon | Apache License 2.0 |

See [`crates/ferrobase-ui/NOTICE.md`](crates/ferrobase-ui/NOTICE.md) for paths
and inventory details.

## Static documentation site fonts

The static site (built from `website/`) bundles the Source Sans Pro web font so the
documentation matches its PocketBase-derived layout without a network
dependency. The font files are not part of the server binary.

| Component | License |
|---|---|
| Source Sans Pro (`website/static/assets/fonts/`) | SIL Open Font License 1.1 |

Copyright 2010-2020 Adobe (http://www.adobe.com/), with Reserved Font Name
"Source". The full license text is in
[`website/static/assets/fonts/OFL.txt`](website/static/assets/fonts/OFL.txt).

## Rust dependencies

The complete Rust dependency inventory is generated into
[`docs/RUST_DEPENDENCIES.md`](docs/RUST_DEPENDENCIES.md) by
[`tools/gen-rust-licenses.mjs`](tools/gen-rust-licenses.mjs) from `Cargo.lock`
(via `cargo metadata`). It lists every registry/git crate the workspace
resolves — direct and transitive, including build-time and platform-specific
crates — with its SPDX license expression, upstream repository and the
deduplicated license texts the crate ships. Ferrobase's own `ferrobase-*`
workspace crates are MIT code covered by [`LICENSE`](LICENSE) and are excluded.
The report is shipped in release archives and in the container image at
`/usr/share/licenses/ferrobase/`.

The pinned graph is licensed under permissive families only:

| License family | Obligation |
|---|---|
| MIT, MIT-0, ISC, 0BSD, Zlib, Unlicense | Keep the copyright/permission notice |
| Apache-2.0 (incl. `LLVM-exception`), BSL-1.0 | Keep the license text and attribution notices |
| BSD-2-Clause, BSD-3-Clause | Keep the copyright notice and disclaimer |
| Unicode-3.0 (Unicode-DFS), CC0-1.0, CDLA-Permissive-2.0 | Attribution or notice retention only |

No GPL, AGPL, SSPL, CPAL, OSL or EPL dependency is linked into the binary. Every
crate is used under an MIT/Apache-2.0-compatible branch, so the combined binary
can be distributed under MIT, including inside closed-source products; the usual
notice-retention obligations apply to the files listed in the report.

`npm run licenses -- --check` regenerates the report in memory
and fails on drift or on a dependency outside the policy allowlist, so a new
copyleft or unlicensed crate cannot reach a release unnoticed.

## Trademarks

No trademark or logo license is granted by the PocketBase MIT license. Ferrobase
uses its own name and iron-box “F” logo. Do not ship PocketBase's name or logo
as the product identity, and do not imply that Ferrobase is an official
PocketBase distribution. Compatibility references such as “PocketBase v0.42.3
compatible” are descriptive and must remain accurate.
