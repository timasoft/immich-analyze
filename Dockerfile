# ---- Stage 1: build ---------------------------------------------------------
FROM rust:1.100-alpine AS builder

# C toolchain for the crates that compile native code (aws-lc-sys, via rustls).
# TLS is rustls only, so no OpenSSL headers are needed.
RUN apk add --no-cache build-base

WORKDIR /app

# Compile the dependencies on their own, against placeholder crate roots, so this
# layer stays cached until Cargo.toml or Cargo.lock change.
# The placeholders `extern crate` every [dependencies] entry (generated from
# Cargo.toml, `-` -> `_`) so the unused-dependency lint stays quiet here; an
# empty stub would flag every dependency. The real build below keeps the lint.
COPY Cargo.toml Cargo.lock ./
RUN mkdir src && \
    sed -n '/^\[dependencies\]/,/^\[/{/^[A-Za-z0-9_-][A-Za-z0-9_-]* *=/{s/ *=.*//;s/-/_/g;s/.*/extern crate & as _;/p;};}' \
        Cargo.toml > src/lib.rs && \
    pkg="$(sed -n 's/^name *= *"\(.*\)"/\1/p' Cargo.toml | head -n 1 | tr '-' '_')" && \
    { cat src/lib.rs; echo "extern crate ${pkg} as _;"; echo 'fn main() {}'; } > src/main.rs && \
    cargo build --release --locked && \
    rm -rf src

# Build the application. `touch` makes sure cargo sees the real sources as newer
# than the placeholder build above.
COPY locales/ ./locales/
COPY src/ ./src/
# VERSION is the release version (git tag without the leading `v`), passed by CI as a
# build arg and compiled in as `immich_analyze::VERSION`. Left empty for local image
# builds, which then report <Cargo version>-dev.
ARG VERSION=""
RUN touch src/main.rs src/lib.rs && \
    if [ -n "${VERSION}" ]; then export IMMICH_ANALYZE_VERSION="${VERSION#v}"; fi && \
    cargo build --release --locked

# ---- Stage 2: runtime -------------------------------------------------------
FROM alpine:3.24

# bash: entrypoint.sh
# ca-certificates: TLS trust store for HTTPS Immich / AI endpoints
# curl: health check
# tzdata: log timestamps follow TZ (e.g. TZ=America/New_York); UTC when unset
RUN apk add --no-cache \
    bash \
    ca-certificates \
    curl \
    tzdata

RUN addgroup -S -g 10001 appuser && \
    adduser -S -D -H -u 10001 -G appuser appuser

# Owned by root and not writable by the runtime user.
COPY --from=builder --chmod=0755 /app/target/release/immich-analyze /usr/local/bin/
COPY --chmod=0755 entrypoint.sh /usr/local/bin/

ENV IMMICH_ANALYZE_HEALTH_PORT=3000
# A port of 0 disables the health server, so the check passes in that case.
HEALTHCHECK --interval=30s --timeout=10s --start-period=5s --retries=3 \
    CMD test "${IMMICH_ANALYZE_HEALTH_PORT}" = "0" || curl -fsS "http://127.0.0.1:${IMMICH_ANALYZE_HEALTH_PORT}/health" || exit 1

ARG VERSION="dev"
LABEL org.opencontainers.image.title="immich-analyze" \
      org.opencontainers.image.description="Immich image analysis service with AI-powered descriptions" \
      org.opencontainers.image.source="https://github.com/upmcplanetracker/immich-analyze" \
      org.opencontainers.image.version="${VERSION}" \
      org.opencontainers.image.licenses="GPL-3.0-or-later" \
      org.opencontainers.image.authors="timasoft, upmcplanetracker"

USER 10001:10001

ENTRYPOINT ["/usr/local/bin/entrypoint.sh"]
