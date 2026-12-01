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

## Rust dependencies

Direct and transitive Rust dependencies are pinned in `Cargo.lock` and carry
their own licenses (predominantly MIT and Apache-2.0). Run `cargo metadata` or a
license-audit tool against `Cargo.lock` when producing a formal distribution
notice bundle. This file covers the PocketBase-derived portions and the
dashboard assets that are vendored into the repository.

## Trademarks

No trademark or logo license is granted by the PocketBase MIT license. Ferrobase
uses its own name and iron-box “F” logo. Do not ship PocketBase's name or logo
as the product identity, and do not imply that Ferrobase is an official
PocketBase distribution. Compatibility references such as “PocketBase v0.42.3
compatible” are descriptive and must remain accurate.
