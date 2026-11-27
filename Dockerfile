# syntax=docker/dockerfile:1

# redeluge: the daemon and the Web UI, in one image.
#
# Two Rust binaries and the C++ libtorrent they drive. No Python, no virtualenv,
# no interpreter: the Web UI assets are compiled into redeluge-web, so the whole
# runtime is two files and a shared library.
#
# Upgrading is a deliberate act. The application is whatever is checked out
# here, dependency versions are pinned in Cargo.lock, and libtorrent comes from
# the distribution rather than floating.

ARG RUST_TAG=1.98.1-slim-trixie
ARG DEBIAN_TAG=trixie-slim

# ---------------------------------------------------------------- build stage
FROM rust:${RUST_TAG} AS builder

ENV CARGO_TERM_COLOR=always \
    CARGO_INCREMENTAL=0

# libtorrent from Debian: trixie ships 2.0.11, the version Deluge is tested
# against, with the pkg-config metadata the bridge's build script needs.
RUN apt-get update \
    && apt-get install -y --no-install-recommends \
        build-essential \
        libssl-dev \
        libtorrent-rasterbar-dev \
        pkg-config \
    && rm -rf /var/lib/apt/lists/*

WORKDIR /src

COPY Cargo.toml Cargo.lock rust-toolchain.toml ./
COPY crates ./crates
COPY contract ./contract
COPY tools ./tools
# Cache mounts keep the registry and the compiled dependencies between builds,
# so editing one source file rebuilds the workspace crates, not all ~270. The
# target directory is a cache, so the binaries are copied out of it.
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/src/target \
    cargo build --release --locked --bin redeluged --bin redeluge-web \
    && mkdir -p /out \
    && cp target/release/redeluged target/release/redeluge-web /out/

# The Web UI assets must have made it into the binary, or the page loads empty.
RUN test "$(strings /out/redeluge-web | grep -c 'deluge-all')" -gt 0

# -------------------------------------------------------------- runtime stage
FROM debian:${DEBIAN_TAG}

# What this image is, for anything that reads a registry rather than a README.
# Both default to "unknown" so a local `docker build` needs no arguments; the
# release workflow passes the version out of Cargo.toml and the commit it built.
ARG VERSION=unknown
ARG REVISION=unknown
LABEL org.opencontainers.image.title="redeluge" \
      org.opencontainers.image.description="Deluge's daemon and Web UI, rewritten in Rust" \
      org.opencontainers.image.version="${VERSION}" \
      org.opencontainers.image.revision="${REVISION}" \
      org.opencontainers.image.source="https://github.com/retorrent/redeluge" \
      org.opencontainers.image.documentation="https://github.com/retorrent/redeluge/wiki" \
      org.opencontainers.image.licenses="GPL-3.0-or-later"

ENV DELUGE_CONFIG_DIR=/config \
    DELUGE_DOWNLOAD_DIR=/downloads \
    DELUGE_WEB_INTERFACE=0.0.0.0 \
    DELUGE_WEB_PORT=8112 \
    DELUGE_WEB_BASE=/ \
    PUID=1000 \
    PGID=1000 \
    UMASK=022

RUN apt-get update \
    && apt-get install -y --no-install-recommends \
        ca-certificates \
        gosu \
        libtorrent-rasterbar2.0t64 \
        tini \
    && rm -rf /var/lib/apt/lists/* \
    && groupadd -g 1000 redeluge \
    && useradd -u 1000 -g redeluge -d /config -s /usr/sbin/nologin redeluge

COPY --from=builder /out/redeluged /usr/local/bin/redeluged
COPY --from=builder /out/redeluge-web /usr/local/bin/redeluge-web
COPY --from=builder /src/tools/migrate_state.py /usr/local/share/redeluge/migrate_state.py

COPY docker/entrypoint.sh docker/run.sh /app/
RUN chmod +x /app/entrypoint.sh /app/run.sh

VOLUME ["/config", "/downloads"]

# 8112 Web UI, 58846 daemon RPC, 58946 BitTorrent peers
EXPOSE 8112 58846 58946 58946/udp

HEALTHCHECK --interval=30s --timeout=5s --start-period=30s --retries=3 \
    CMD redeluge-web --health-check || exit 1

ENTRYPOINT ["/usr/bin/tini", "--", "/app/entrypoint.sh"]
