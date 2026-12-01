# Release archives (P0.2)

Produced and verified on 2026-12-01 from `0cc3abb` on branch `p02-release-work`;
the packaging tool and this record were committed as **`a800c12`**. Built with
`tools/release/package.mjs` (Node 22.23.0, Rust/cargo 1.97.1). This closes
the P0.2 "four archives exist, checksums match, each passes the smoke test"
criterion; see [`docs/todo.md`](todo.md) for the remaining manual publish step.

Archives live outside the repository (`/tmp/fb-release-dist`) and are **not**
committed. The workflow remains read-only: publishing a GitHub release is still
a manual step (see "Publishing" below).

## Release payload

Exactly what `.github/workflows/release.yml` ships:

| Archive path | Source |
| --- | --- |
| `ferrobase` | `target/<target>/release/ferrobase` (mode 0755) |
| `README.md` | `README.md` |
| `LICENSE` | `LICENSE` |
| `THIRD_PARTY_NOTICES.md` | `THIRD_PARTY_NOTICES.md` |
| `production.md` | `docs/production.md` |
| `docs/RUST_DEPENDENCIES.md` | `docs/RUST_DEPENDENCIES.md` (kept under `docs/` so the license links resolve) |

## Matrix results

Version **0.1.0** for every archive. `--version` was executed from the
*extracted archive* (not from the build directory), and each binary really ran.

| Target | Build environment | Bytes | SHA-256 | Archive `--version` | Clean-dir smoke |
| --- | --- | --- | --- | --- | --- |
| `x86_64-unknown-linux-gnu` | Docker `rust:1.97-bookworm` (arm64) cross-compiled with `gcc-x86-64-linux-gnu`; ran in `debian:bookworm-slim` (linux/amd64) | 11,079,037 | `a318bceda6cc4da281917a19711119ef569bc833e49dc999d14182f6d50fac2a` | PASS | PASS |
| `aarch64-unknown-linux-gnu` | Docker `rust:1.97-bookworm` (arm64, native); ran in `debian:bookworm-slim` (linux/arm64) | 10,548,557 | `91dc138ebd65a1318ae0917355e9851483990c68545d8e69cbafba4475043764` | PASS | PASS |
| `aarch64-apple-darwin` | Host `cargo build --release --locked -p ferrobase-cli --target aarch64-apple-darwin` (native, macOS arm64) | 9,839,690 | `a7a12013445d775f16a8ae81364e0594aa9a52d6ebad74296224baed7bca9e0c` | PASS | PASS |
| `x86_64-apple-darwin` | Host `cargo build --release --locked -p ferrobase-cli --target x86_64-apple-darwin` (Clang cross-arch, `MACOSX_DEPLOYMENT_TARGET=11.0`, executed via Rosetta 2) | 10,492,911 | `15dc8e00502cc8fc95941f51b032970624604a7bb740f2a56663ec8f36f7ba74` | PASS | PASS |

Independent checks (`shasum -a 256` vs the shipped `.sha256`) match for all four
archives.

### Smoke test evidence

Every archive was extracted into an empty directory and served on loopback:

| Target | `/api/health` | `/_/` | Notes |
| --- | --- | --- | --- |
| `aarch64-apple-darwin` | `200` `{"message":"API is healthy.","code":200,"data":{}}` | `200` (index HTML) | native macOS process, `serve --http 127.0.0.1:18101 --dir ./pb_data` |
| `x86_64-apple-darwin` | `200` same envelope | `200` | native process under Rosetta 2, port 18102 |
| `aarch64-unknown-linux-gnu` | `200` same envelope | `200` (4,033 bytes, index HTML) | `debian:bookworm-slim` linux/arm64 container, port 18093 |
| `x86_64-unknown-linux-gnu` | `200` same envelope | `200` (4,033 bytes, index HTML) | `debian:bookworm-slim` linux/amd64 container (Docker Desktop emulation), port 18094 |

The container checks use `bash`'s `/dev/tcp` because `debian:bookworm-slim` has
no `curl`; the requests are plain HTTP/1.0 `GET`s.

## What `tools/release/package.mjs` does

For each requested target it:

1. resolves the version from `cargo metadata` (`ferrobase-cli`),
2. builds with `cargo build --release --locked -p ferrobase-cli --target <target>`
   (natively, or inside `--docker-image` with an optional `--docker-prepare`),
3. stages exactly the six payload files and asserts the staging tree has no
   extras,
4. writes `ferrobase-<version>-<target>.tar.gz` plus `.sha256` (checksum file
   names the archive, standard `<sha>  <file>` format),
5. verifies the archive: gzip magic, checksum file vs actual digest, exact tar
   member list with no absolute/`..` names, extracted files byte-identical to
   the checkout, binary mode `0755`, no symlinks, and the extracted
   `ferrobase --version` output equal to `ferrobase version <version>`.

`--verify-only` skips build/repackaging; `--dist` selects the output directory.
Cross/foreign targets must name a `--docker-image` (build) and/or `--run-image`
(run) because the script never silently assumes a translator.

Packaging is deterministic: the tar stream is written in-process as ustar with
sorted members, uid/gid 0, a fixed `SOURCE_DATE_EPOCH` mtime (default
2024-01-01T00:00:00Z), and a gzip header without filename/timestamp/OS byte.
Repacking an unchanged binary produced byte-identical archives (same SHA-256)
in repeated runs.

## Reproduction commands

Run from the repository root. On a machine that can build and run each target
natively (the GitHub matrix: Ubuntu x86_64/arm64, macOS arm64) the plain command
covers everything:

```bash
node tools/release/package.mjs --dist /tmp/fb-release-dist
```

This host is arm64 macOS with only the two Apple targets installed, so the
Linux targets were built inside Docker (`rust:1.97-bookworm`, already cached):

```bash
# macOS targets (native host builds; --target-dir keeps each build isolated)
node tools/release/package.mjs --target aarch64-apple-darwin --dist /tmp/fb-release-dist \
  --target-dir /tmp/fb-rel-target
node tools/release/package.mjs --target x86_64-apple-darwin --dist /tmp/fb-release-dist \
  --target-dir /tmp/fb-rel-target-x64

# Linux arm64: native inside a native-arm64 container
node tools/release/package.mjs --target aarch64-unknown-linux-gnu --dist /tmp/fb-release-dist \
  --target-dir /tmp/fb-rel-target-linux-arm64 \
  --docker-image rust:1.97-bookworm \
  --cargo-registry-mount "$HOME/.cargo/registry" \
  --run-image debian:bookworm-slim

# Linux x86_64: cross-compiled inside the arm64 container (rustup target + gcc cross),
# then executed in an amd64 Debian container
node tools/release/package.mjs --target x86_64-unknown-linux-gnu --dist /tmp/fb-release-dist \
  --target-dir /tmp/fb-rel-target-linux-x64 \
  --docker-image rust:1.97-bookworm \
  --docker-prepare 'sed -i "s|deb.debian.org|mirrors.aliyun.com|g" /etc/apt/sources.list.d/debian.sources && apt-get update -qq && apt-get install -y -qq gcc-x86-64-linux-gnu && rustup target add x86_64-unknown-linux-gnu && export CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_LINKER=x86_64-linux-gnu-gcc CC_x86_64_unknown_linux_gnu=x86_64-linux-gnu-gcc' \
  --cargo-registry-mount "$HOME/.cargo/registry" \
  --run-image debian:bookworm-slim

# Re-verify everything without rebuilding
node tools/release/package.mjs --verify-only --dist /tmp/fb-release-dist
```

The last command is the acceptance check: it ends with the four-row matrix and
exits `0` only when every archive passes checksum, member, payload and
`--version` verification.

## Blockers and environment notes

**No blocker remains: all four archives exist, checksums match and each binary
ran.** The following are environment observations, not product gaps:

- This host has only `aarch64-apple-darwin`, `x86_64-apple-darwin` and
  `x86_64-unknown-linux-gnu` installed, and no Linux C toolchain. Linux builds
  therefore ran in Docker; `aarch64-unknown-linux-gnu` needed an explicit
  `rustup target add` inside the container and x86_64 needed
  `gcc-x86-64-linux-gnu` as the linker (`CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_LINKER`).
- `deb.debian.org` stalled inside containers on this network, so the documented
  x86_64 command rewrites apt sources to `mirrors.aliyun.com`. Public CI builds
  natively and needs none of this.
- Docker Desktop's virtiofs bind mounts intermittently surfaced spurious
  `can't find crate` errors when the cargo target directory lived on the host.
  `package.mjs` now builds into a Docker volume and copies only the finished
  binary back to the bind-mounted `--target-dir`, which fixed the flake.

## Publishing (manual)

The release workflow uploads artifacts and never publishes. To attach these
archives to a release once a `v0.1.0` tag exists:

```bash
gh release create v0.1.0 \
  /tmp/fb-release-dist/ferrobase-0.1.0-*.tar.gz \
  /tmp/fb-release-dist/ferrobase-0.1.0-*.tar.gz.sha256
```

That step is intentionally out of scope for this change (no push/remote writes
from the P0.2 verification run).