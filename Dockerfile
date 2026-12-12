# Build stage
FROM rust:1-slim-bookworm AS builder

WORKDIR /app

# Cache dependencies separately so source/UI edits rebuild in seconds
COPY Cargo.toml Cargo.lock ./
RUN mkdir src \
    && echo "pub fn _dummy() {}" > src/lib.rs \
    && echo "fn main() {}" > src/main.rs \
    && cargo build --release --locked \
    && rm -rf src target/release/deps/web_chat* target/release/web-chat*

# Copy real application sources and compile only the app crate
COPY src ./src
COPY index.html chat.html style.css client.js ./
RUN cargo build --release --locked

# Runtime stage
FROM debian:bookworm-slim

RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates curl \
    && rm -rf /var/lib/apt/lists/* \
    && useradd -m -u 10001 appuser \
    && mkdir -p /data \
    && chown appuser:appuser /data

WORKDIR /app
COPY --from=builder /app/target/release/web-chat /usr/local/bin/web-chat

USER appuser

ENV PORT=3000 \
    DATABASE_URL=sqlite:///data/chat.db?mode=rwc \
    RUST_LOG=info

EXPOSE 3000

HEALTHCHECK --interval=30s --timeout=3s --start-period=5s --retries=3 \
    CMD curl -fsS http://localhost:3000/health || exit 1

CMD ["web-chat"]
