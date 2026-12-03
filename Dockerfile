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
# The runtime is `scratch`, so the binary is fully static: built for the musl target, which
# carries its own C runtime and needs no system libraries in the final image. The server's
# dependency tree has no native TLS (OpenSSL), so the static link works without extra packages.
RUN apt-get update && apt-get install -y --no-install-recommends musl-tools && rm -rf /var/lib/apt/lists/*
# The target must be added to the toolchain the repo pins (rust-toolchain.toml), so the toolchain
# file is copied first and `rustup` runs inside /app.
COPY rust-toolchain.toml ./
RUN rustup target add x86_64-unknown-linux-musl
COPY --from=planner /app/recipe.json recipe.json
# The root `[patch.crates-io]` points `sync_wrapper` at a vendored path crate. Cargo must be
# able to read it while cooking the dependency layer, so copy it in before `cook`.
COPY vendor vendor
RUN cargo chef cook --release --target x86_64-unknown-linux-musl --recipe-path recipe.json
COPY . .
RUN cargo build --release --target x86_64-unknown-linux-musl --bin ${BIN}  && strip target/x86_64-unknown-linux-musl/release/${BIN}  && cp target/x86_64-unknown-linux-musl/release/${BIN} /app/app-bin

# ---- Stage 3: minimal runtime -------------------------------------------
# `scratch` contains nothing but the binary and the CA bundle, so the image is only as large
# as the stripped server. The user is numeric because `scratch` has no account database.
FROM scratch AS runtime
COPY --from=builder /etc/ssl/certs/ca-certificates.crt /etc/ssl/certs/ca-certificates.crt
COPY --from=builder /app/app-bin /usr/local/bin/app
USER 10001:10001
ENTRYPOINT ["/usr/local/bin/app"]
