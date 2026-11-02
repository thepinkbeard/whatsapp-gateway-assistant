FROM rust:1.94-bookworm AS builder

WORKDIR /app

COPY Cargo.toml Cargo.lock ./
COPY third_party/whatsapp-rust ./third_party/whatsapp-rust

# Compile dependencies in a layer that changes only when Cargo.toml or
# Cargo.lock changes. The application source is copied afterwards, allowing
# Buildx to reuse this expensive release build on normal code-only changes.
RUN mkdir src \
    && printf 'fn main() {}\n' > src/main.rs \
    && cargo build --release --locked \
    && rm -rf src

COPY src ./src

# The previous step left an empty `fn main() {}` binary, and its mtime is newer
# than the sources just copied. Cargo then prints "Finished" in under a second
# and keeps that stub. Touch the sources and drop this package's artifacts so
# the real binary is what gets published.
RUN find src -type f -exec touch {} + \
    && cargo clean -p whatsapp-api \
    && cargo build --release --locked

FROM debian:bookworm-slim

RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates libsqlite3-0 \
    && rm -rf /var/lib/apt/lists/*

WORKDIR /app

RUN groupadd --system --gid 10001 app \
    && useradd --system --uid 10001 --gid app --home-dir /app --shell /usr/sbin/nologin app

COPY --from=builder --chown=app:app /app/target/release/whatsapp-api /usr/local/bin/whatsapp-api

RUN mkdir -p /app/data \
    && chown app:app /app/data

USER app

EXPOSE 8080

CMD ["whatsapp-api"]
