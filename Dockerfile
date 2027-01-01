# syntax=docker/dockerfile:1
# Four variants share every stage below and differ only in the cargo features
# (`recursor,profiles`, plus optional `jemalloc`/`xdp`) and the user the
# container runs as. See docs/deployment.md#the-four-images for the variant
# matrix, feature semantics, build commands and host requirements.
#
# `--target` is required: an untargeted build produces the LAST stage, i.e. the
# root XDP image, under whatever tag you passed. For example:
#   docker build --target runtime -t ghcr.io/<org>/doggy-dns:main .
#
# The eBPF stage needs nightly + rust-src + bpf-linker, so it only runs for the
# `xdp` feature; the userspace and jemalloc-only images then cost nothing for it.
# All variants compile `aws-lc-sys`/`ring` (rustls default features), which is
# why the builder carries a C toolchain and cmake, and why the runtime is
# glibc-based Debian rather than a static musl link.
#
# Registry mirrors are ARGs so a build behind a slow or blocked path can be
# redirected without editing this file:
#
#   --build-arg BUILDER_IMAGE=docker.m.daocloud.io/library/rust:1-slim-bookworm
#   --build-arg RUNTIME_IMAGE=docker.m.daocloud.io/library/debian:12-slim
#   --build-arg APT_MIRROR=mirrors.ustc.edu.cn
#   --build-arg CARGO_MIRROR_INDEX=sparse+https://rsproxy.cn/index/
#   --build-arg GHPROXY=https://gh-proxy.com/

# Overriding BUILDER_IMAGE/RUNTIME_IMAGE replaces the pinned digest; append
# the mirror's own @sha256:... digest when reproducibility matters.
#
# Digests pin the multi-arch manifests observed on 2027-01-01. Update them
# together with the mirror examples above when refreshing either image.
ARG BUILDER_IMAGE=docker.io/library/rust:1-slim-bookworm@sha256:caa025454039d15b7ee1b7b546feda744fd691614fb9a9299c92b33459e0d7de
ARG RUNTIME_IMAGE=docker.io/library/debian:12-slim@sha256:8fc23199a66929a35c183c2592c022cd5a99f07fd512fc0e1b9cee4b7329fe2c

# ----------------------------------------------------------------------------
# builder: the release binary, with or without the XDP fast path.
# ----------------------------------------------------------------------------
FROM ${BUILDER_IMAGE} AS builder

# `FEATURES` is the cargo feature list. The default includes the built-in
# recursive resolver and CPU profiles, so a local `docker build` matches the
# published images (CI passes the list explicitly); a plain `cargo build` still
# excludes both.
# `BPF_LINKER_VERSION` is pinned to what .github/actions/setup-bpf/action.yml
# installs, so the image and CI load the same linker into the same verifier.
ARG FEATURES=recursor,profiles
ARG BPF_LINKER_VERSION=v0.12.0
ARG CARGO_MIRROR_INDEX=
ARG GHPROXY=
# Set by Docker BuildKit; podman/buildah leaves it empty, so the build falls back
# to the machine's own `uname -m`. Either spelling is accepted (`amd64`/`x86_64`,
# `arm64`/`aarch64`) because the two conventions come from the two builders.
# bpf-linker ships one prebuilt binary per architecture.
ARG TARGETARCH
# Extra flags for the release build. The workspace's `profile.release` uses fat
# LTO and one codegen unit, which needs more memory than a small local VM has;
# `--build-arg CARGO_EXTRA_ARGS='--config profile.release.lto=false -j 1'`
# builds the same code with a link a 2 GiB host survives. CI leaves it empty.
ARG CARGO_EXTRA_ARGS=
# Debian mirror *host* to install from, e.g. `mirrors.ustc.edu.cn`. Empty means
# the image's own `deb.debian.org`. Only the hostname is rewritten, so the
# `/debian` and `/debian-security` paths the base images already use stay valid;
# bookworm keeps its URIs in the deb822 `.sources` file, so both layouts are
# handled.
ARG APT_MIRROR=
# rustup's download host, e.g. `https://rsproxy.cn`. `rust-toolchain.toml` pins
# `stable` (and `xdp/rust-toolchain.toml` pins `nightly` + `rust-src`), so every
# build downloads a toolchain from `static.rust-lang.org` before it compiles
# anything — on a network where that host is slow, the download alone takes tens
# of minutes; a mirror makes it a minute. Empty means rustup's own default.
ARG RUSTUP_MIRROR=

RUN if [ -n "${APT_MIRROR}" ]; then \
        for f in /etc/apt/sources.list /etc/apt/sources.list.d/debian.sources; do \
            [ -f "$f" ] && sed -i -E \
                "s|(https?://)deb\.debian\.org|\1${APT_MIRROR}|g; \
                 s|(https?://)security\.debian\.org|\1${APT_MIRROR}|g" "$f"; \
        done; \
    fi

RUN apt-get update \
    && apt-get install -y --no-install-recommends \
        build-essential \
        ca-certificates \
        clang \
        cmake \
        curl \
        libclang-dev \
        perl \
        pkg-config \
        zstd \
    && rm -rf /var/lib/apt/lists/*

# A crates.io mirror is written to the cargo home the `rust` image already uses,
# so both the workspace build and the nested eBPF build pick it up.
RUN if [ -n "${CARGO_MIRROR_INDEX}" ]; then \
        mkdir -p /usr/local/cargo && \
        printf '[source.crates-io]\nreplace-with = "mirror"\n\n[source.mirror]\nregistry = "%s"\n' \
            "${CARGO_MIRROR_INDEX}" > /usr/local/cargo/config.toml; \
    fi

WORKDIR /src
COPY . /src

# Build the eBPF program first when the fast path is asked for: the root build
# then points `build.rs` at this exact artifact, so only one toolchain,
# bpf-linker and `-Z build-std` invocation is needed.
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/usr/local/cargo/git \
    --mount=type=cache,target=/src/target \
    --mount=type=cache,target=/src/xdp/target \
    set -eux; \
    if [ -n "${RUSTUP_MIRROR}" ]; then \
        export RUSTUP_DIST_SERVER="${RUSTUP_MIRROR}" RUSTUP_UPDATE_ROOT="${RUSTUP_MIRROR}/rustup"; \
    fi; \
    # FEATURES may be any list (e.g. jemalloc); only xdp needs the eBPF stage.
    needs_xdp=; \
    case ",${FEATURES}," in *,xdp,*) needs_xdp=1 ;; esac; \
    if [ -n "${needs_xdp}" ]; then \
        rustup toolchain install nightly --profile minimal --component rust-src; \
        arch="${TARGETARCH:-$(uname -m)}"; \
        case "${arch}" in \
            amd64|x86_64) linker_arch=x86_64 ;; \
            arm64|aarch64) linker_arch=aarch64 ;; \
            *) echo "unsupported architecture for bpf-linker: ${arch}" && exit 1 ;; \
        esac; \
        # 26 MB, and a slow or proxying path can stall partway. The archive goes
        # through a file rather than a pipe so a failed curl fails this layer
        # instead of feeding a truncated body to `tar`, and the version check is
        # the backstop that the binary actually extracted and runs.
        linker_sha256=; \
        case "${BPF_LINKER_VERSION}:${linker_arch}" in \
            v0.12.0:x86_64) linker_sha256=6789717c8cb6a2a5d920f3b6bfac2bd7efc00f6228ecd149108a99699a75c679 ;; \
            v0.12.0:aarch64) linker_sha256=5e201e69dafac7af98f9788f1c68edd5ccc8fa0805093f899bf02bd2947b3935 ;; \
            *) echo "warning: no pinned sha256 for bpf-linker ${BPF_LINKER_VERSION} (${linker_arch})" >&2 ;; \
        esac; \
        curl --fail -sSL --retry 5 --retry-all-errors --retry-delay 3 --max-time 900 \
            -o /tmp/bpf-linker.tar.zst \
            "${GHPROXY}https://github.com/aya-rs/bpf-linker/releases/download/${BPF_LINKER_VERSION}/bpf-linker-${linker_arch}-unknown-linux-musl.tar.zst"; \
        test -s /tmp/bpf-linker.tar.zst; \
        if [ -n "${linker_sha256}" ]; then \
            echo "${linker_sha256}  /tmp/bpf-linker.tar.zst" | sha256sum -c -; \
        fi; \
        tar -xI zstd -C /usr/local/bin -f /tmp/bpf-linker.tar.zst; \
        rm -f /tmp/bpf-linker.tar.zst; \
        bpf-linker --version; \
        cd /src/xdp; \
        cargo build --locked -Z build-std=core,alloc --release --target bpfel-unknown-none; \
        cd /src; \
        export DOGGY_DNS_XDP_ELF=/src/xdp/target/bpfel-unknown-none/release/doggy-dns-xdp-ebpf; \
    fi; \
    # An arm64 jemalloc build must assume the largest page size a host may use:
    # one built for 4 KiB pages aborts on a 64 KiB-page host. The variable is
    # only read by jemalloc-sys, so it is harmless on the other arms.
    arch="${TARGETARCH:-$(uname -m)}"; \
    case "${arch}" in arm64|aarch64) export JEMALLOC_SYS_WITH_LG_PAGE=16 ;; esac; \
    if [ -n "${FEATURES}" ]; then \
        cargo build --locked --release --features "${FEATURES}" ${CARGO_EXTRA_ARGS}; \
    else \
        cargo build --locked --release ${CARGO_EXTRA_ARGS}; \
    fi; \
    cp /src/target/release/doggy-dns /usr/local/bin/doggy-dns

# ----------------------------------------------------------------------------
# runtime: Debian slim + the CA bundle the forward/Nacos paths need.
# ----------------------------------------------------------------------------
FROM ${RUNTIME_IMAGE} AS runtime-base

ARG APT_MIRROR=
# The repository this image belongs to, published as the OCI `source`
# annotation. It is what GitHub uses to link the ghcr package to the repository
# when the image is pushed from a command line (a workflow push links it on its
# own), and what the package page shows. Override it if you publish a fork
# elsewhere.
ARG SOURCE_URL=https://github.com/opc-source/doggy-dns
ARG VERSION=dev
ARG REVISION=unknown

LABEL org.opencontainers.image.source="${SOURCE_URL}"
LABEL org.opencontainers.image.version="${VERSION}"
LABEL org.opencontainers.image.revision="${REVISION}"

RUN if [ -n "${APT_MIRROR}" ]; then \
        for f in /etc/apt/sources.list /etc/apt/sources.list.d/debian.sources; do \
            [ -f "$f" ] && sed -i -E \
                "s|(https?://)deb\.debian\.org|\1${APT_MIRROR}|g; \
                 s|(https?://)security\.debian\.org|\1${APT_MIRROR}|g" "$f"; \
        done; \
    fi

RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates \
    && rm -rf /var/lib/apt/lists/*

COPY --from=builder /usr/local/bin/doggy-dns /usr/local/bin/doggy-dns

# The binary's default config path is `config/doggy-dns.toml` relative to the
# working directory, and its first argument may name another file. This baked
# default is the smallest forward-only config that answers DNS and exposes the
# probes — `config/doggy-dns.toml` in the repository is a development sample and
# would not even start here (its OTLP block needs ${OPENOBSERVE_PASSWORD}). A
# deployment mounts its own file over it; see examples/deploy/.
COPY examples/deploy/container-default.toml /app/config/doggy-dns.toml
WORKDIR /app
EXPOSE 53/udp 53/tcp
ENTRYPOINT ["/usr/local/bin/doggy-dns"]

# Userspace variant: unprivileged, and answering on port 53 is granted through
# `NET_BIND_SERVICE` in the pod spec rather than by running as root.
FROM runtime-base AS runtime

RUN useradd --system --create-home --uid 65532 --user-group \
        --shell /usr/sbin/nologin doggy
USER 65532:65532

# XDP variant: loading and attaching an eBPF program, and pinning the cache map
# into the host's bpffs, need root plus the capabilities in the pod spec. It
# also has to be the process that survives a restart on the pinned map, so the
# image stays single-process and privileged.
FROM runtime-base AS runtime-xdp

USER root
