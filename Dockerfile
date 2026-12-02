# Multi-stage build using cargo-chef for dependency layer caching.
# Produces a small final image for the server/CLI binaries.
#
# Build the reference server (default) or another binary:
#   docker build -t tpt-erp-rust --build-arg BIN=server .
#   docker build -t tpt-erp-rust --build-arg BIN=quickstart .
#
# Base images are pinned by digest so a rebuild cannot silently pick up a different
# toolchain or OS. Refresh the digests deliberately, not implicitly.

# ---- Stage 1: planning ---------------------------------------------------
# Upstream cargo-chef image (the previous `ghcr.io/rust-chef/...` name is not published).
FROM --platform=$BUILDPLATFORM lukemathwalker/cargo-chef:latest-rust-1.97@sha256:6dce65df3d7430c797e94348b4cf36d8d5876b63ca54f35dbfd37a97c42d0add AS chef
WORKDIR /app

# ---- Stage 2: dependency caching ----------------------------------------
FROM chef AS planner
COPY . .
RUN cargo chef prepare --recipe-path recipe.json

FROM chef AS builder
ARG BIN=server
# No global `crt-static`: it breaks proc-macro crates. The runtime is glibc-based, so a
# dynamically linked binary runs there.
COPY --from=planner /app/recipe.json recipe.json
# The root `[patch.crates-io]` points `sync_wrapper` at a vendored path crate. Cargo must be
# able to read it while cooking the dependency layer, so copy it in before `cook`.
COPY vendor vendor
RUN cargo chef cook --release --recipe-path recipe.json
COPY . .
RUN cargo build --release --bin ${BIN}

# ---- Stage 3: minimal runtime -------------------------------------------
# The runtime must match the builder's OS: the cargo-chef image is Debian 13 (trixie, glibc 2.41),
# and a binary built there fails on bookworm (glibc 2.36) with "GLIBC_2.38 not found".
FROM debian:trixie-slim@sha256:8aa5a7bf5a1955bddbe7d74fcdd0b91ab30e74362a8b73af672b0481b35b44a0 AS runtime
# ARG does not carry across stages; re-declare it so the COPY below resolves.
ARG BIN=server
RUN apt-get update \
 && apt-get install -y --no-install-recommends ca-certificates \
 && rm -rf /var/lib/apt/lists/* \
 && useradd --system --uid 10001 --no-create-home tpt
WORKDIR /app
COPY --from=builder /app/target/release/${BIN} /usr/local/bin/app
USER tpt
ENTRYPOINT ["/usr/local/bin/app"]
