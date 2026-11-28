# Stage 1: Build application
FROM rust:1.100-alpine AS builder

RUN apk add --no-cache \
    ca-certificates \
    pkgconfig \
    openssl-dev \
    build-base

WORKDIR /app

COPY Cargo.toml Cargo.lock ./

RUN mkdir -p src && \
    echo "fn main() {}" > src/main.rs

RUN cargo fetch --locked

COPY src/ ./src/
COPY locales/ ./locales/

RUN cargo build --release --locked

# Stage 2: Final runtime image
FROM alpine:3.24

# tzdata: log timestamps follow TZ (e.g. TZ=America/New_York); UTC when TZ is unset
RUN apk add --no-cache \
    ca-certificates \
    openssl \
    curl \
    bash \
    tzdata

RUN addgroup -S appuser && adduser -S appuser -G appuser

COPY --from=builder --chown=appuser:appuser /app/target/release/immich-analyze /usr/local/bin/

COPY --chown=appuser:appuser entrypoint.sh /usr/local/bin/
RUN chmod +x /usr/local/bin/entrypoint.sh

WORKDIR /app
RUN chown appuser:appuser /app

ENV IMMICH_ANALYZE_HEALTH_PORT=3000
HEALTHCHECK --interval=30s --timeout=10s --start-period=5s --retries=3 \
    CMD curl -f http://localhost:${IMMICH_ANALYZE_HEALTH_PORT}/health

LABEL org.opencontainers.image.source="https://github.com/upmcplanetracker/immich-analyze"
LABEL org.opencontainers.image.description="Immich image analysis service with AI-powered descriptions"
LABEL org.opencontainers.image.version="0.6.1"
LABEL org.opencontainers.image.authors="timasoft, upmcplanetracker"

USER appuser

ENTRYPOINT ["/usr/local/bin/entrypoint.sh"]
