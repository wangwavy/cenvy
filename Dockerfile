# Multi-stage build for the single-binary `cenvy` server (Rust 2024 + bundled SQLite + rustls).
FROM rust:1-slim-bookworm AS builder

WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY crates ./crates

RUN cargo build --release --locked -p runtime --bin cenvy

FROM debian:bookworm-slim AS runtime

# No CA certificates are needed: the program brings its own.
RUN useradd --system --create-home --home-dir /var/lib/cenvy --shell /usr/sbin/nologin cenvy

COPY --from=builder /src/target/release/cenvy /usr/local/bin/cenvy
COPY LICENSE.md /usr/share/doc/cenvy/LICENSE.md

ENV CENVY_BIND_ADDR=0.0.0.0:8080 \
    CENVY_DB_PATH=/var/lib/cenvy/cenvy.db

WORKDIR /var/lib/cenvy
VOLUME /var/lib/cenvy
USER cenvy
EXPOSE 8080

ENTRYPOINT ["cenvy"]
CMD ["serve"]
