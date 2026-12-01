# Licensing and extending Ferrobase

Ferrobase is an independent, PocketBase-compatible BaaS. It is **not** an
official PocketBase distribution and is not affiliated with or endorsed by
PocketBase.

## The short version

| Work | License | What you must do |
|---|---|---|
| Ferrobase Rust code | MIT (`LICENSE`) | Keep the copyright + permission notice when redistributing source or binaries |
| PocketBase-derived code/behavior | MIT, © Gani Georgiev | Keep the upstream MIT notice for copied/ported/substantial portions |
| Embedded dashboard (`ui/dist` derivative) | MIT + bundled third-party licenses | Keep `crates/ferrobase-ui/NOTICE.md`, the bundled license files, and mark modifications |
| `types.d.ts` | MIT | Keep `crates/ferrobase-core/NOTICE.md` and the upstream notice |
| Rust dependencies (crates.io) | Permissive only — see [`RUST_DEPENDENCIES.md`](RUST_DEPENDENCIES.md) | Keep the notices/texts the generated bundle lists |
| Ferrobase name / iron-box logo | No trademark license from PocketBase | Use Ferrobase branding; do not imply official PocketBase endorsement |
| PocketBase name / logo | PocketBase's marks | Descriptive compatibility references only; do not use as product identity |

The full upstream MIT text and the bundled-library inventory are in
[`THIRD_PARTY_NOTICES.md`](../THIRD_PARTY_NOTICES.md).

## What MIT means for an extension

MIT is permissive. It allows:

- commercial and closed-source products;
- modifying the code and distributing binaries;
- sublicensing or relicensing **your own** additions;
- running a hosted service without publishing your modifications.

It requires, for copies or substantial portions of the covered software:

1. retain the copyright notice;
2. retain the permission notice (the MIT text);
3. retain the “AS IS” warranty disclaimer.

It does **not** require you to publish your modifications, and it does not
grant patent or trademark rights.

## If you extend Ferrobase

### Rust plugins

Plugins compiled into the binary are ordinary Rust code. You may license your
plugin however you like, but the combined binary distribution must still
include Ferrobase's `LICENSE` and `THIRD_PARTY_NOTICES.md`, plus any notices
required by your plugin's dependencies.

If a plugin copies PocketBase code or the dashboard assets, keep the upstream
MIT notice for those portions. Do not remove `crates/ferrobase-ui/NOTICE.md` or
`crates/ferrobase-core/NOTICE.md` from source distributions.

### Fork or rebrand

You may fork and rebrand Ferrobase. Keep:

- the root MIT license and copyright notice for the Ferrobase code you received;
- the PocketBase MIT notice for the PocketBase-derived portions;
- the bundled browser-library/font licenses;
- a clear statement that your fork is not the official Ferrobase or PocketBase
  distribution.

You do not need permission from the Ferrobase authors to publish a fork, but
you cannot remove the upstream notices from the portions that came from
PocketBase.

### Changing the project license

You can license **your own** new code under Apache-2.0, AGPL, a commercial
license, or another terms set. You cannot unilaterally remove the MIT grant
from code that was already received under MIT. A common structure is:

- `LICENSE` — your new project license;
- `THIRD_PARTY_NOTICES.md` — the retained MIT notice for PocketBase-derived
  files and bundled assets;
- per-file headers or a NOTICE file identifying modified upstream files.

If you relicense the whole repository, audit every file for copied upstream
content first. The dashboard and `types.d.ts` are the obvious vendored pieces;
the Rust port also follows upstream behavior and may contain translated
structures.

## Release checklist

Before publishing a binary, container image, or hosted static build:

- [ ] `LICENSE` is present in the source tree and in the release archive/image.
- [ ] `THIRD_PARTY_NOTICES.md` is present and names PocketBase + dashboard libs.
- [ ] `crates/ferrobase-ui/NOTICE.md` and `crates/ferrobase-core/NOTICE.md` are
      included in source distributions.
- [ ] Bundled `libs/` and `fonts/` license files are intact.
- [ ] Modified dashboard files are described as modified (the NOTICE does this).
- [ ] No PocketBase logo or name is used as the Ferrobase product identity.
- [ ] Compatibility claims are accurate and not phrased as official endorsement.
- [ ] [`docs/RUST_DEPENDENCIES.md`](RUST_DEPENDENCIES.md) is regenerated from
      `Cargo.lock` (`python3 scripts/gen_rust_licenses.py`) and included in the
      archive/image.
- [ ] `python3 scripts/gen_rust_licenses.py --check` passes — the
      license-policy gate fails on a stale bundle or on any dependency outside
      the permissive allowlist. The release workflow runs it before packaging.

## What this project already does

- Root [`LICENSE`](../LICENSE) is MIT for Ferrobase's own code.
- [`THIRD_PARTY_NOTICES.md`](../THIRD_PARTY_NOTICES.md) contains the PocketBase
  MIT text, the dashboard inventory and the browser-library/font table.
- The dashboard NOTICE records the upstream version, path, modification scope
  and byte inventory.
- Release tarballs copy `LICENSE`, `THIRD_PARTY_NOTICES.md` and
  `docs/RUST_DEPENDENCIES.md`; the Docker image installs them under
  `/usr/share/licenses/ferrobase/`.
- [`docs/RUST_DEPENDENCIES.md`](RUST_DEPENDENCIES.md) is the generated Rust
  dependency bundle: every crate pinned in `Cargo.lock`, its SPDX expression,
  upstream repository and deduplicated license texts, plus the policy verdict.
- `python3 scripts/gen_rust_licenses.py --check` is the license-policy gate: it
  fails on drift and on any dependency outside the permissive allowlist, and the
  release workflow runs it before packaging.
- The static site links to the license and notices from its footer.

This document is a practical compliance guide, not legal advice. For a
commercial launch, have counsel review the final distribution and trademark
usage.
