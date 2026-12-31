# The musubi-syncd container image (docs/ops/container.md).
# Base images are pinned by digest; the builder's Rust matches rust-toolchain.toml.

# Every RUN is in a stage of the building machine, so an image for the other
# architecture needs no emulation.

FROM --platform=$BUILDPLATFORM rust:1.99.0-slim-trixie@sha256:2752b332db73fdbb7dc576f06c82ed1f312005784ef913d7e04a28f5f55dc581 AS build
WORKDIR /src
ARG BUILDARCH TARGETARCH
# The compiler, C library and Rust target for the other architecture. /cross holds
# the settings cargo and the C code of SQLite and ring need; empty for the own one.
RUN set -eu; mkdir /out; : >/cross; \
    if [ "$TARGETARCH" != "$BUILDARCH" ]; then \
        case "$TARGETARCH" in \
            amd64) cpu=x86_64 gcc=gcc-x86-64-linux-gnu ;; \
            arm64) cpu=aarch64 gcc=gcc-aarch64-linux-gnu ;; \
            *) echo "no build for $TARGETARCH, only amd64 and arm64" >&2; exit 1 ;; \
        esac; \
        apt-get update; \
        apt-get install -y --no-install-recommends "$gcc" "libc6-dev-$TARGETARCH-cross"; \
        rm -rf /var/lib/apt/lists/*; \
        rustup target add "$cpu-unknown-linux-gnu"; \
        linker="CARGO_TARGET_$(echo "$cpu" | tr a-z A-Z)_UNKNOWN_LINUX_GNU_LINKER"; \
        { \
            echo "export CARGO_BUILD_TARGET=$cpu-unknown-linux-gnu"; \
            echo "export $linker=$cpu-linux-gnu-gcc"; \
            echo "export CC_${cpu}_unknown_linux_gnu=$cpu-linux-gnu-gcc"; \
            echo "export AR_${cpu}_unknown_linux_gnu=$cpu-linux-gnu-ar"; \
        } >/cross; \
    fi
COPY . .
# The cache mounts keep the registry and target dir between local builds; the
# binary is copied out of the target mount because the mount is not in the layer.
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/src/target \
    . /cross \
    && cargo build --release --locked -p musubi-syncd \
    && install "target/${CARGO_BUILD_TARGET:-.}/release/musubi-syncd" /out/musubi-syncd
# After the build, so a new commit does not repeat it. An image without its commit
# is refused.
ARG REVISION
RUN test -n "$REVISION" || { echo "build with --build-arg REVISION=<commit>" >&2; exit 1; }

# What the image adds to Debian besides the binary; none of it depends on the
# architecture.
FROM --platform=$BUILDPLATFORM debian:trixie-slim@sha256:8aa5a7bf5a1955bddbe7d74fcdd0b91ab30e74362a8b73af672b0481b35b44a0 AS root
# TLS to providers verifies against the system roots (rustls-platform-verifier).
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates \
    && groupadd --system --gid 10001 musubi \
    && useradd --system --uid 10001 --gid musubi --no-create-home --home-dir /nonexistent musubi \
    && install -D -m 0644 -t /root-fs/etc/ssl/certs /etc/ssl/certs/ca-certificates.crt \
    && install -m 0644 -t /root-fs/etc /etc/passwd /etc/group \
    && install -d -o musubi -g musubi -m 0700 /root-fs/data

FROM debian:trixie-slim@sha256:8aa5a7bf5a1955bddbe7d74fcdd0b91ab30e74362a8b73af672b0481b35b44a0
COPY --from=root /root-fs/ /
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

ARG REVISION
LABEL org.opencontainers.image.revision="$REVISION" \
      org.opencontainers.image.source="https://github.com/f-tuma/musubi-sync" \
      org.opencontainers.image.licenses="MIT"
