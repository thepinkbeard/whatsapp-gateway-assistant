# Whisper.cpp (pinned). Kept as its own stage so Rust source rebuilds do not
# recompile the C++ toolchain.
FROM debian:bookworm AS whisper-build

RUN apt-get update \
    && apt-get install -y --no-install-recommends \
        build-essential \
        ca-certificates \
        cmake \
        git \
    && rm -rf /var/lib/apt/lists/*

# v1.9.6 — latest stable as of 2026-11-23.
ARG WHISPER_CPP_REF=v1.9.6
WORKDIR /src
RUN git clone --depth 1 --branch "${WHISPER_CPP_REF}" https://github.com/ggerganov/whisper.cpp.git \
    && cmake -S whisper.cpp -B build \
        -DCMAKE_BUILD_TYPE=Release \
        -DGGML_NATIVE=OFF \
        -DBUILD_SHARED_LIBS=OFF \
    && cmake --build build -j"$(nproc)" --target whisper-cli

# Multilingual ggml-base (~148 MB). Separate stage so model fetch is cached
# independently of Rust and whisper.cpp rebuilds.
FROM debian:bookworm-slim AS whisper-model

RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates curl \
    && rm -rf /var/lib/apt/lists/*

# Published SHA-256 from https://huggingface.co/ggerganov/whisper.cpp (ggml-base.bin).
ARG WHISPER_MODEL_SHA256=60ed5bc3dd14eea856493d334349b405782ddcaf0028d4b5df4088345fba2efe
WORKDIR /opt/whisper
RUN curl -fsSL -o ggml-base.bin \
        https://huggingface.co/ggerganov/whisper.cpp/resolve/main/ggml-base.bin \
    && echo "${WHISPER_MODEL_SHA256}  ggml-base.bin" | sha256sum -c -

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
    && apt-get install -y --no-install-recommends \
        ca-certificates \
        ffmpeg \
        libsqlite3-0 \
    && rm -rf /var/lib/apt/lists/*

WORKDIR /app

RUN groupadd --system --gid 10001 app \
    && useradd --system --uid 10001 --gid app --home-dir /app --shell /usr/sbin/nologin app

COPY --from=builder --chown=app:app /app/target/release/whatsapp-api /usr/local/bin/whatsapp-api
COPY --from=whisper-build /src/build/bin/whisper-cli /usr/local/bin/whisper-cli
COPY --from=whisper-model /opt/whisper/ggml-base.bin /opt/whisper/ggml-base.bin

RUN mkdir -p /app/data \
    && chown app:app /app/data /opt/whisper

ENV WHISPER_MODEL_PATH=/opt/whisper/ggml-base.bin

USER app

EXPOSE 8080

CMD ["whatsapp-api"]
