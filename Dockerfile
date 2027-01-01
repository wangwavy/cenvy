# Multi-stage build for the single-binary `cenvy` server (Rust 2024 + bundled SQLite + rustls).
# `rust:1-slim-bookworm` satisfies edition 2024, resolver 3, and std APIs used by paynow-qr (Rust 1.88+).
FROM rust:1-slim-bookworm AS builder

WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY crates ./crates

RUN cargo build --release --locked -p runtime --bin cenvy

FROM debian:bookworm-slim AS runtime

RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates \
    && rm -rf /var/lib/apt/lists/* \
    && useradd --system --create-home --home-dir /var/lib/cenvy --shell /usr/sbin/nologin cenvy

COPY --from=builder /src/target/release/cenvy /usr/local/bin/cenvy

ENV CENVY_BIND_ADDR=0.0.0.0:8080 \
    CENVY_DB_PATH=/var/lib/cenvy/cenvy.db

WORKDIR /var/lib/cenvy
VOLUME /var/lib/cenvy
USER cenvy
EXPOSE 8080

ENTRYPOINT ["cenvy"]
CMD ["serve"]
