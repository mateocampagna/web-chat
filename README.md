# web-chat

[![CI](https://github.com/mateocampagna/web-chat/actions/workflows/ci.yml/badge.svg)](https://github.com/mateocampagna/web-chat/actions/workflows/ci.yml)
![Rust](https://img.shields.io/badge/Rust-2021-black?logo=rust)
![Axum](https://img.shields.io/badge/Axum-0.8-blue)
![SQLite](https://img.shields.io/badge/SQLite-WAL-003B57?logo=sqlite)
![License: MIT](https://img.shields.io/badge/License-MIT-green.svg)

A secure, low-latency real-time messaging web application built with **Rust (Axum + Tokio)**, **WebSockets**, **JWT + bcrypt authentication**, and **SQLite (WAL mode via SQLx)**, paired with a zero-build retro terminal frontend.

---

## Preview

| Login | Chat Room |
| :---: | :---: |
| ![Login Screen](./assets/login-preview.png) | ![Chat Screen](./assets/chat-preview.png) |

---

## Architecture

```mermaid
flowchart LR
    Client["Browser Client<br/>(WS + Marked/KaTeX + DOMPurify)"]
    Auth["/register & /login<br/>tower_governor (Rate Limit)<br/>bcrypt + JWT"]
    WS["/ws?token=JWT<br/>Axum WebSocket Upgrade"]
    Bus["tokio::sync::broadcast<br/>(One-to-Many Fan-Out)"]
    DB[("SQLite (WAL Mode)<br/>Async Pool via SQLx")]

    Client -->|HTTP POST| Auth
    Auth -->|Verify / Hash| DB
    Auth -->|Signed JWT| Client
    Client <-->|Full-Duplex WS| WS
    WS -->|Load Last 100 / Persist| DB
    WS <-->|Broadcast Events| Bus
```

### Security & Engineering Highlights
- **Server-Side Trust Boundaries:** JWTs are verified *before* completing the WebSocket handshake (`/ws?token=...`). Usernames and deterministic user colors are derived exclusively server-side from verified claims, preventing client-side identity spoofing.
- **Brute-Force Protection:** Per-IP token-bucket rate limiting via `tower_governor` on `/login` and `/register` (burst of 5 requests, then 1 per 30 s per IP), with background stale-entry pruning.
- **Defense-in-Depth Against XSS:** The server only stores and relays raw text. Client-rendered Markdown, code blocks (Highlight.js), and math (KaTeX) are sanitized with **DOMPurify** before DOM insertion, and usernames/timestamps are HTML-escaped.
- **Concurrent SQLite Persistence:** Async SQLx connection pool configured with `PRAGMA journal_mode = WAL`, `synchronous = NORMAL`, and `busy_timeout = 5000` for concurrent read/write performance; automatically replays the latest 100 messages on connect.
- **Observability & Operations:** Structured logging via `tracing` (`RUST_LOG`), `/health` readiness endpoint, environment-driven `PORT` and `DATABASE_URL`, and a multi-stage non-root `Dockerfile`.

---

## Benchmarks

End-to-end WebSocket fan-out benchmark (`examples/bench.rs`) running against the real Axum + Tokio server with **disk-backed SQLite (WAL mode)** persistence enabled on every message.

**Environment:** AMD Ryzen 7 5700G (8C/16T), Fedora Linux, `cargo run --release --example bench`.

| Concurrency | Messages Sent | Total Deliveries | Fan-Out Throughput | p50 Latency | p95 Latency | p99 Latency |
| ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| 10 clients | 100 | 1,000 | **120,879 msg/s** | 4.33 ms | 7.31 ms | 7.60 ms |
| 50 clients | 100 | 5,000 | **442,918 msg/s** | 5.72 ms | 9.85 ms | 10.29 ms |
| 100 clients | 100 | 10,000 | **449,354 msg/s** | 9.83 ms | 19.78 ms | 21.09 ms |

Reproduce locally:

```bash
cargo run --release --example bench
```

---

## Quick Start

### Option 1: Docker Compose (Recommended)

```bash
git clone https://github.com/mateocampagna/web-chat.git
cd web-chat
JWT_SECRET="replace-with-a-long-random-secret" docker compose up --build
```

Open `http://localhost:3000` (health check at `http://localhost:3000/health`).

### Option 2: Local with Cargo

Requires Rust (2021 edition or later).

```bash
git clone https://github.com/mateocampagna/web-chat.git
cd web-chat

cp .env.example .env
# Edit .env and set JWT_SECRET to a long random string

cargo run --release
```

Control log verbosity with `RUST_LOG`:

```bash
RUST_LOG=info cargo run    # default
RUST_LOG=debug cargo run   # verbose diagnostics
```

---

## Testing & Quality Checks

The integration test suite (`tests/integration.rs`) validates health checks, input validation, duplicate registration conflicts (`409`), bcrypt login (`200`/`401`), unauthorized WebSocket rejection (`401`), end-to-end server-side anti-spoofing over real RFC 6455 WebSockets, SQLite history replay, and `tower_governor` rate limiting (`429`).

```bash
cargo clippy --all-targets -- -D warnings
cargo test --all-targets
```

---

## Deployment

The container reads `PORT`, `DATABASE_URL`, and `JWT_SECRET` from environment variables and exposes `GET /health` for liveness/readiness probes.

- **Render / Railway:** Connect this repository, select the included `Dockerfile`, set `JWT_SECRET` as a secret env var, and mount a persistent disk at `/data` (default `DATABASE_URL=sqlite:///data/chat.db?mode=rwc`).
- **Fly.io:** Run `fly launch` (auto-detects `Dockerfile`), attach a volume mounted at `/data`, and set `fly secrets set JWT_SECRET=...`.

---

## Project Structure

```text
.
├── src/
│   ├── lib.rs             # Router composition, SQLite WAL init, rate-limit middleware
│   ├── main.rs            # Binary entrypoint (env config & TCP listener)
│   ├── state.rs           # Shared AppState (broadcast channel, DB pool, JWT secret)
│   └── handlers.rs        # Auth endpoints, WebSocket loop, health check, static assets
├── tests/
│   └── integration.rs     # End-to-end HTTP, WebSocket, SQLite & rate-limit tests
├── examples/
│   └── bench.rs           # Concurrent WebSocket fan-out + persistence benchmark
├── Dockerfile             # Multi-stage non-root container build
├── docker-compose.yml     # Local one-command deployment with persistent volume
├── .env.example           # Environment configuration template
└── index.html / chat.html / client.js / style.css
```

---

## License

MIT License — see [`LICENSE`](./LICENSE). Built by **Mateo Campagna**.
