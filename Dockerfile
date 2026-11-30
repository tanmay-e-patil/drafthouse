# syntax=docker/dockerfile:1

# Compiles natively on the target architecture: the Alpine Rust toolchain's
# host triple is already <arch>-unknown-linux-musl, so no --target is needed.
FROM lukemathwalker/cargo-chef:0.1.78-rust-1.100-alpine3.24 AS chef

RUN apk add --no-cache build-base musl-dev pkgconf ca-certificates

WORKDIR /app

# Only the inputs Cargo needs. Docs, migrations, infra, compose files etc.
# never reach the Rust stages, so editing them cannot invalidate a compile.
FROM chef AS sources

COPY Cargo.toml Cargo.lock ./
COPY ingress ingress
COPY crates crates
COPY dal dal
COPY nanoservices nanoservices

FROM sources AS planner

RUN cargo chef prepare --recipe-path recipe.json

# Rebuilt only when dependencies or the workspace layout change.
FROM chef AS cacher

COPY --from=planner /app/recipe.json recipe.json

RUN --mount=type=cache,id=cargo-registry,target=/usr/local/cargo/registry \
    --mount=type=cache,id=cargo-git,target=/usr/local/cargo/git \
    cargo chef cook --release --recipe-path recipe.json \
        -p ingress -p migrate-pg -p migrate-scylla

FROM sources AS builder

COPY --from=cacher /app/target target

RUN --mount=type=cache,id=cargo-registry,target=/usr/local/cargo/registry \
    --mount=type=cache,id=cargo-git,target=/usr/local/cargo/git \
    cargo build --release -p ingress -p migrate-pg -p migrate-scylla \
    && install -D target/release/ingress /out/app/ingress \
    && install -D target/release/migrate-pg /out/app/migrate-pg \
    && install -D target/release/migrate-scylla /out/app/migrate-scylla

FROM alpine:3.19

RUN apk add --no-cache ca-certificates

WORKDIR /app

COPY migrations /app/migrations
COPY --from=builder /out/app/ /app/

ENTRYPOINT ["/app/ingress"]
