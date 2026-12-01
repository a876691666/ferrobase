# syntax=docker/dockerfile:1.7
#
# Ferrobase production image.
#
#   docker build -t ferrobase:local .
#   docker run --rm -p 8090:8090 -v ferrobase_data:/pb_data ferrobase:local
#
# Stage 1 compiles the release binary with the same profile as `cargo build
# --release -p ferrobase-cli`; stage 2 is a slim Debian runtime that runs as an
# unprivileged user with `/pb_data` as the only writable state.
#
# The release profile (thin LTO, one codegen unit, stripped symbols, panic=abort)
# lives in Cargo.toml. Nothing here needs a C toolchain at runtime: rusqlite is
# built with its bundled SQLite and TLS is rustls (see Cargo.toml).

# ---- build -----------------------------------------------------------------
FROM rust:1.97-bookworm AS builder

ARG VERSION=0.1.0

WORKDIR /build

# Copy only what the workspace needs to build. `.dockerignore` keeps `target/`,
# `pb_data/`, tests and most docs out of the context; the generated license
# report is the one doc imported into the runtime stage below.
COPY Cargo.toml Cargo.lock ./
COPY crates ./crates

# BuildKit cache mounts keep the cargo registry and the target directory between
# builds; the binary is copied out of the cache in the same layer because a
# cache mount is not part of the resulting image.
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/build/target,sharing=locked \
    cargo build --release --locked -p ferrobase-cli \
    && cp /build/target/release/ferrobase /build/ferrobase

# ---- runtime ---------------------------------------------------------------
FROM debian:bookworm-slim AS runtime

ARG VERSION=0.1.0

LABEL org.opencontainers.image.title="ferrobase" \
      org.opencontainers.image.description="PocketBase-compatible BaaS written in Rust" \
      org.opencontainers.image.version="${VERSION}" \
      org.opencontainers.image.licenses="MIT" \
      org.opencontainers.image.source="https://github.com/a876691666/ferrobase"

# `ca-certificates` is required for outbound TLS (OAuth2 providers, SMTP,
# webhooks). Everything else is provided by the static Rust binary.
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates \
    && rm -rf /var/lib/apt/lists/* \
    && groupadd --system --gid 1000 ferrobase \
    && useradd --system --uid 1000 --gid ferrobase \
         --home-dir /pb_data --shell /usr/sbin/nologin ferrobase \
    && mkdir -p /pb_data \
    && chown ferrobase:ferrobase /pb_data

COPY --from=builder /build/ferrobase /usr/local/bin/ferrobase

# License bundle required for binary redistribution: the root MIT license, the
# PocketBase-derived notices, and the generated Rust dependency report that
# lists every crate in the binary with its license text.
COPY LICENSE THIRD_PARTY_NOTICES.md docs/RUST_DEPENDENCIES.md \
     /usr/share/licenses/ferrobase/

# The data directory is the only writable path. Named volumes inherit this
# ownership on first use; bind mounts must be chowned to uid/gid 1000.
WORKDIR /pb_data
VOLUME ["/pb_data"]

USER ferrobase

EXPOSE 8090

# SIGTERM triggers the same graceful shutdown as Ctrl+C (cron stop, OnTerminate,
# SQLite close), so `docker stop` does not cut requests or WAL checkpointing.
STOPSIGNAL SIGTERM

ENTRYPOINT ["/usr/local/bin/ferrobase"]
CMD ["serve", "--http", "0.0.0.0:8090", "--dir", "/pb_data"]