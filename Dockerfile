FROM rust:1.100-alpine3.24 AS builder
WORKDIR /build
RUN apk add --no-cache pkgconfig openssl-dev openssl-libs-static
RUN rustup component add rustfmt clippy

# PROFILE: "release" (CI/production) or "dev" (demo/e2e — debug_assert enabled)
ARG PROFILE=release

COPY Cargo.toml Cargo.lock ./
COPY crates/ crates/

# Build with persistent cargo cache (incremental compilation across runs)
RUN --mount=type=cache,target=/build/target \
    --mount=type=cache,target=/usr/local/cargo/registry \
    if [ "$PROFILE" = "dev" ]; then \
      cargo build -p gantry && cp target/debug/gantry /gantry; \
    else \
      CARGO_PROFILE_RELEASE_LTO=true cargo build --release -p gantry && cp target/release/gantry /gantry; \
    fi

# CHECK: "true" runs fmt/clippy/test during build (CI), "false" skips (local dev).
# Declared after the build so both values share the cached build layer above.
ARG CHECK=false
# Unit tests embed the fixture configs; .dockerignore admits only these files from tests/.
COPY tests/fixtures/ tests/fixtures/
RUN --mount=type=cache,target=/build/target \
    --mount=type=cache,target=/usr/local/cargo/registry \
    if [ "$CHECK" = "true" ]; then \
      cargo fmt --check \
      && cargo clippy --workspace --all-targets -- -D warnings \
      && cargo test --workspace; \
    fi

FROM scratch
COPY --from=builder /etc/ssl/certs/ca-certificates.crt /etc/ssl/certs/
COPY --from=builder /gantry /gantry
ENTRYPOINT ["/gantry"]
