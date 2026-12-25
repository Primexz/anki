# syntax=docker/dockerfile:1
FROM --platform=$BUILDPLATFORM node:24-bookworm-slim AS web
WORKDIR /src/web
COPY web/package*.json ./
RUN npm ci --no-audit --no-fund
COPY web/ ./
RUN npm run build && test -s dist/index.html

# Prebuilt ONNX Runtime needs newer glibc and libstdc++ in both stages.
FROM rust:1.100.1-trixie AS build
WORKDIR /src
ENV CARGO_BUILD_JOBS=3 CARGO_PROFILE_DEV_DEBUG=0
ARG ANKI_SEMANTIC=true
RUN if [ "$ANKI_SEMANTIC" = true ]; then \
      apt-get update && apt-get install -y --no-install-recommends \
        clang cmake libssl-dev pkg-config && rm -rf /var/lib/apt/lists/*; \
    else test "$ANKI_SEMANTIC" = false; fi
COPY Cargo.toml Cargo.lock rust-toolchain.toml ./
COPY crates/ crates/
COPY migrations/ migrations/
COPY --from=web /src/web/dist/ web/dist/
RUN test -s crates/anki-retrieval/src/schema.sql && test -s crates/anki-embeddings/src/schema.sql
RUN if [ "$ANKI_SEMANTIC" = true ]; then \
      cargo build --locked --release --bin anki; \
    else cargo build --locked --release --bin anki --no-default-features; fi

FROM debian:trixie-slim
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates curl libgomp1 libstdc++6 \
    && rm -rf /var/lib/apt/lists/* \
    && groupadd --gid 10001 anki \
    && useradd --uid 10001 --gid anki --home-dir /var/lib/anki --no-create-home --shell /usr/sbin/nologin anki \
    && install -d -m 0700 -o anki -g anki /var/lib/anki
COPY --from=build /src/target/release/anki /usr/local/bin/anki
COPY LICENSE /usr/share/doc/anki/LICENSE
ENV ANKI_HOME=/var/lib/anki
USER 10001:10001
RUN anki --version
VOLUME ["/var/lib/anki"]
EXPOSE 7391
HEALTHCHECK --interval=30s --timeout=5s --start-period=15s --retries=3 \
    CMD ["curl", "--fail", "--silent", "--show-error", "--max-time", "4", "--output", "/dev/null", "http://127.0.0.1:7391/ready"]
ENTRYPOINT ["/usr/local/bin/anki"]
CMD ["serve", "--bind", "0.0.0.0:7391"]
