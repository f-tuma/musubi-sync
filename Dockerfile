# The musubi-syncd container image (docs/ops/container.md).
# Base images are pinned by digest; the builder's Rust matches rust-toolchain.toml.

FROM rust:1.99.0-slim-trixie@sha256:2752b332db73fdbb7dc576f06c82ed1f312005784ef913d7e04a28f5f55dc581 AS build
WORKDIR /src
COPY . .
# The cache mounts keep the registry and target dir between local builds; the
# binary is copied out of the target mount because the mount is not in the layer.
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/src/target \
    cargo build --release --locked -p musubi-syncd \
    && install -D target/release/musubi-syncd /out/musubi-syncd

FROM debian:trixie-slim@sha256:8aa5a7bf5a1955bddbe7d74fcdd0b91ab30e74362a8b73af672b0481b35b44a0
# TLS to providers verifies against the system roots (rustls-platform-verifier).
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates \
    && rm -rf /var/lib/apt/lists/* \
    && groupadd --system --gid 10001 musubi \
    && useradd --system --uid 10001 --gid musubi --no-create-home --home-dir /nonexistent musubi \
    && install -d -o musubi -g musubi -m 0700 /data
COPY --from=build /out/musubi-syncd /usr/local/bin/musubi-syncd
# Memory of closed tenants goes back to the system. A free block of 32 KiB or more
# does at once, which is most of what SQLite holds for a tenant. Two arenas bound
# the smaller ones: by default threads get up to 8 arenas per core, and each keeps
# what tenants opened on its threads have freed.
ENV MALLOC_ARENA_MAX=2 MALLOC_MMAP_THRESHOLD_=32768
USER musubi:musubi
VOLUME ["/data"]
EXPOSE 8080
ENTRYPOINT ["musubi-syncd"]
CMD ["serve", "--config", "/etc/musubi-syncd/config.json"]

# Last, so a new commit only rebuilds this layer. An image without its commit is refused.
ARG REVISION
RUN test -n "$REVISION" || { echo "build with --build-arg REVISION=<commit>" >&2; exit 1; }
LABEL org.opencontainers.image.revision="$REVISION" \
      org.opencontainers.image.source="https://github.com/f-tuma/musubi-sync" \
      org.opencontainers.image.licenses="MIT"
