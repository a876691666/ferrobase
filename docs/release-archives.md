# Release archives (P0.2)

> **2026-12-02 update (latest):** the `r5j` four-target set verified **4/4 PASS
> at `20370af`** in `/tmp/fb-release-r5j` (checksum, exact members, payload,
> extracted `--version`), but it is **stale**: `20370af` predates the plugin
> facade (`8096261`), CSS `url()` (`c8fb860`), record-service transaction
> (`caa4437`), `OnServe` priority (`e7b1a06`), JS/HTML hardening (`5707442`),
> URL/CSS escaping (`187dbef`) and W23 read-path hydration (`3c92f9b`).
> The **`r5k` rebuild is partial: 2/4** — both macOS targets were rebuilt from
> `3c92f9b` and verified in `/tmp/fb-release-r5k`, with clean-dir smoke
> (`/api/health` and `/_/` both `200`); the two Linux targets are **not built**
> because the Docker daemon is unavailable. `r5k` is not a complete set, `r5j`
> remains stale, and neither is published. The matrix below documents
> the earlier `/tmp/fb-release-final` set from `44507eb` and is kept as
> historical evidence.

Produced and verified on 2026-12-01 from final tree **`44507eb`** (the
packaging tool was introduced in **`a800c12`**). Built with
`tools/release/package.mjs` (Node 22.23.0, Rust/cargo 1.97.1). The historical
P0.2 "four archives exist, checksums match, each passes the smoke test"
criterion was met for that tree and later for `r5j` at `20370af`; both sets are
now historical. See [`docs/todo.md`](todo.md) for the partial `r5k` rebuild and
the remaining manual publish step.

Archives live outside the repository (`/tmp/fb-release-final`) and are **not**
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
| `x86_64-unknown-linux-gnu` | Docker `rust:1.97-bookworm` (arm64) cross-compiled with `gcc-x86-64-linux-gnu`; ran in `debian:bookworm-slim` (linux/amd64) | 11,065,451 | `2595e4f607c0eb81bd197ebbb786525bbe1cf19dd8ad960e6ba3956bd8d6c9e3` | PASS | PASS |
| `aarch64-unknown-linux-gnu` | Docker `rust:1.97-bookworm` (arm64, native); ran in `debian:bookworm-slim` (linux/arm64) | 10,540,437 | `a48a08d37263fe040b66890851958d137715ef65744b3e7c363661a339e4a84e` | PASS | PASS |
| `aarch64-apple-darwin` | Host `cargo build --release --locked -p ferrobase-cli --target aarch64-apple-darwin` (native, macOS arm64) | 9,833,497 | `769bae80a9e011b6e5cc7f71b677a792391e6884ada1e8ab2e79b56ec3e5bfa4` | PASS | PASS |
| `x86_64-apple-darwin` | Host `cargo build --release --locked -p ferrobase-cli --target x86_64-apple-darwin` (Clang cross-arch, `MACOSX_DEPLOYMENT_TARGET=11.0`, executed via Rosetta 2) | 10,485,664 | `fc80264ecb29fe61beb28d07cfcd643c8969e8d13f8fb0969899e844e1a2064e` | PASS | PASS |

Independent checks (`shasum -a 256` vs the shipped `.sha256`) match for all four
archives.

### `r5j` smoke (`20370af`) — **stale**

The post-HTML-context set was also exercised beyond `--version`. It is kept as
historical evidence for `20370af`; `r5k` must repeat these checks.

| Target | Clean data/migrations dir | `/api/health` | `/_/` |
| --- | --- | --- | --- |
| `aarch64-apple-darwin` | native macOS process, `serve --http 127.0.0.1:18115 --dir .../data --migrationsDir .../migrations` | `200` healthy envelope | `200` |
| `x86_64-unknown-linux-gnu` | `debian:bookworm-slim` `--platform linux/amd64`, archive mounted read-only and extracted in `/run/fb` | `200` healthy envelope | `200` |

The `aarch64-unknown-linux-gnu` and `x86_64-apple-darwin` `r5j` archives pass
extracted `--version`; they were not re-run under loopback smoke in this pass.

### `r5k` partial rebuild (current tree) — **2/4**

Built in `/tmp/fb-release-r5k` from the current source tree (`master`
`3c92f9b`; the docs-only `feat/docs3` branch does not change the binary).
The two macOS targets are complete and verified; the Linux targets could not be
packaged because the Docker daemon is unavailable on this host.

| Target | Bytes | SHA-256 | Archive `--version` | Clean-dir smoke |
| --- | ---: | --- | --- | --- |
| `aarch64-apple-darwin` | 10,057,468 | `53eeb8f16beb6e57aabf293153b0e59fa78c081392609350edadd7030e9d865f` | PASS | PASS — native macOS process; `/api/health` and `/_/` `200` |
| `x86_64-apple-darwin` | 10,737,476 | `2b7430e1920e17d5a28b11ae72037693fdfc784ec4ec9fa4b6b321d8e70fd3c5` | PASS | PASS — native/translated macOS process; `/api/health` and `/_/` `200` |
| `x86_64-unknown-linux-gnu` | — | — | **NOT BUILT** | Docker daemon unavailable |
| `aarch64-unknown-linux-gnu` | — | — | **NOT BUILT** | Docker daemon unavailable |

`r5k` is **not a complete four-target set**: do not publish it as one, and do not
describe `r5j` as current. The Linux targets must be built and verified (with a
clean-dir smoke) on a host with a working Docker daemon before P0.2 can close.

### Smoke test evidence

Every archive was extracted into an empty directory and served on loopback:

| Target | `/api/health` | `/_/` | Notes |
| --- | --- | --- | --- |
| `aarch64-apple-darwin` | `200` `{"message":"API is healthy.","code":200,"data":{}}` | `200` (index HTML) | native macOS process, `serve --http 127.0.0.1:18201 --dir ./pb_data` |
| `x86_64-apple-darwin` | `200` same envelope | `200` | native process under Rosetta 2, port 18202 |
| `aarch64-unknown-linux-gnu` | `200` same envelope | `200` (4,033 bytes, index HTML) | `debian:bookworm-slim` linux/arm64 container, port 18203 |
| `x86_64-unknown-linux-gnu` | `200` same envelope | `200` (4,033 bytes, index HTML) | `debian:bookworm-slim` linux/amd64 container (Docker Desktop emulation), port 18204 |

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
node tools/release/package.mjs --dist /tmp/fb-release-final
```

This host is arm64 macOS with only the two Apple targets installed, so the
Linux targets were built inside Docker (`rust:1.97-bookworm`, already cached):

```bash
# macOS targets (native host builds; --target-dir keeps each build isolated)
node tools/release/package.mjs --target aarch64-apple-darwin --dist /tmp/fb-release-final \
  --target-dir /tmp/fb-rel-target
node tools/release/package.mjs --target x86_64-apple-darwin --dist /tmp/fb-release-final \
  --target-dir /tmp/fb-rel-target-x64

# Linux arm64: native inside a native-arm64 container
node tools/release/package.mjs --target aarch64-unknown-linux-gnu --dist /tmp/fb-release-final \
  --target-dir /tmp/fb-rel-target-linux-arm64 \
  --docker-image rust:1.97-bookworm \
  --cargo-registry-mount "$HOME/.cargo/registry" \
  --run-image debian:bookworm-slim

# Linux x86_64: cross-compiled inside the arm64 container (rustup target + gcc cross),
# then executed in an amd64 Debian container
node tools/release/package.mjs --target x86_64-unknown-linux-gnu --dist /tmp/fb-release-final \
  --target-dir /tmp/fb-rel-target-linux-x64 \
  --docker-image rust:1.97-bookworm \
  --docker-prepare 'sed -i "s|deb.debian.org|mirrors.aliyun.com|g" /etc/apt/sources.list.d/debian.sources && apt-get update -qq && apt-get install -y -qq gcc-x86-64-linux-gnu && rustup target add x86_64-unknown-linux-gnu && export CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_LINKER=x86_64-linux-gnu-gcc CC_x86_64_unknown_linux_gnu=x86_64-linux-gnu-gcc' \
  --cargo-registry-mount "$HOME/.cargo/registry" \
  --run-image debian:bookworm-slim

# Re-verify everything without rebuilding
node tools/release/package.mjs --verify-only --dist /tmp/fb-release-final
```

The last command is the acceptance check: it ends with the four-row matrix and
exits `0` only when every archive passes checksum, member, payload and
`--version` verification.

## Blockers and environment notes

**The historical `44507eb` and `r5j` (`20370af`) sets each had all four
archives, matching checksums and a binary that ran.** The `r5j` set is stale
relative to the current tree. The `r5k` rebuild is **partial (2/4)**: both
macOS targets are built and smoke-tested, while the two Linux targets are
blocked because the Docker daemon is unavailable on this host. The following
are environment observations, not product gaps:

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

The release workflow uploads artifacts and never publishes. `/tmp/fb-release-r5k`
currently holds only the two macOS archives (Linux not built because the Docker
daemon is unavailable), so **do not publish it yet**. Once all four targets are
built and verified into `/tmp/fb-release-r5k` and a `v0.1.0` tag exists:

```bash
node tools/release/package.mjs --verify-only --dist /tmp/fb-release-r5k
gh release create v0.1.0 \
  /tmp/fb-release-r5k/ferrobase-0.1.0-*.tar.gz \
  /tmp/fb-release-r5k/ferrobase-0.1.0-*.tar.gz.sha256
```

That step is intentionally out of scope for this change (no push/remote writes
from the P0.2 verification run). Do not publish the stale `r5j` or
`/tmp/fb-release-final` sets.