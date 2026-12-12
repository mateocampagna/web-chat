# web-chat

[![CI](https://github.com/mateocampagna/web-chat/actions/workflows/ci.yml/badge.svg)](https://github.com/mateocampagna/web-chat/actions/workflows/ci.yml)
[![Live Demo](https://img.shields.io/badge/Live%20Demo-Render-46E3B7?logo=render&logoColor=black)](https://web-chat-24yk.onrender.com/)
![Rust](https://img.shields.io/badge/Rust-2021-black?logo=rust)
![Axum](https://img.shields.io/badge/Axum-0.8-blue)
![SQLite](https://img.shields.io/badge/SQLite-WAL-003B57?logo=sqlite)
![License: MIT](https://img.shields.io/badge/License-MIT-green.svg)

A secure, low-latency real-time messaging web application built with **Rust (Axum + Tokio)**, **WebSockets**, **JWT + bcrypt authentication**, and **SQLite (WAL mode via SQLx)**, paired with a zero-build retro terminal UI featuring a live online-users sidebar.

**Live Demo:** [https://web-chat-24yk.onrender.com/](https://web-chat-24yk.onrender.com/) *(Render free tier — initial wake-up may take ~30 s after inactivity).*

---

## Preview

| Login | Chat Room |
| :---: | :---: |
| ![Login Screen](./assets/login-preview.png) | ![Chat Screen](./assets/chat-preview.png) |

---

## Architecture

```mermaid
flowchart LR
    Client["Browser Client<br/>(WS + Online Sidebar + DOMPurify)"]
    Auth["/register & /login<br/>SmartIpKeyExtractor Rate Limit<br/>spawn_blocking bcrypt + JWT"]
    WS["/ws?token=JWT<br/>Axum WS + Per-Socket Token Bucket<br/>RAII Presence Tracking"]
    Bus["tokio::sync::broadcast<br/>(Messages & Presence Fan-Out)"]
    DB[("SQLite (WAL Mode)<br/>Show Last 500 / Retain Last 10,000")]

    Client -->|HTTP POST| Auth
    Auth -->|Verify / Hash| DB
    Auth -->|Signed JWT| Client
    Client <-->|Full-Duplex WS| WS
    WS -->|Load 500 / Persist & Prune 10k| DB
    WS <-->|Broadcast Events| Bus
```

### Features & Security Hardening
- **Real-Time Presence Sidebar:** Reference-counted per-username connection tracking with a RAII `Drop` guard (`PresenceGuard`) broadcasts deduplicated online users across multi-tab sessions and cleans up immediately on disconnect.
- **Server-Side Trust Boundaries:** JWTs are verified *before* upgrading `/ws?token=...`. Usernames, deterministic colors, and timestamps are enforced exclusively server-side from verified claims, blocking identity spoofing.
- **Layered Rate Limiting & Anti-Abuse:**
  - Proxy-aware per-IP rate limiting via `tower_governor` (`SmartIpKeyExtractor`, supporting `X-Forwarded-For` behind reverse proxies like Render) on `/login` and `/register`.
  - Per-connection token-bucket rate limiter inside the WebSocket loop to stop authenticated message floods.
  - Configurable `MAX_USERS` hard cap (default `1,000`) to protect demo database capacity.
- **Async-Safe Auth & Constant-Time Login Mitigation:** CPU-intensive `bcrypt` hashing and verification run off the Tokio executor via `tokio::task::spawn_blocking`, with dummy-hash verification on unknown users to mitigate timing-based username enumeration.
- **Bounded History & Rolling SQLite Retention:** Displays the latest **500 messages** (both on WebSocket connect and capped in the DOM), while SQLite (WAL mode via SQLx) retains a rolling window of the latest **10,000 messages** via indexed primary-key pruning.
- **Defense-in-Depth Against XSS & Clickjacking:** Strict username allowlist (`a-z`, `0-9`, `_`, `-`), DOMPurify sanitization with fail-closed HTML escaping for Markdown/LaTeX/code blocks, and HTTP security headers (`X-Content-Type-Options: nosniff`, `X-Frame-Options: DENY`, `Referrer-Policy: no-referrer`).

---

## Benchmarks

End-to-end WebSocket fan-out benchmark (`examples/bench.rs`) running against the real Axum + Tokio server with **disk-backed SQLite (WAL mode)** persistence enabled on every message.

**Environment:** AMD Ryzen 7 5700G (8C/16T), Fedora Linux, `cargo run --release --example bench`.

| Concurrency | Messages Sent | Total Deliveries | Fan-Out Throughput | p50 Latency | p95 Latency | p99 Latency |
| ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| 10 clients | 100 | 1,000 | **99,505 msg/s** | 5.50 ms | 9.31 ms | 9.61 ms |
| 50 clients | 100 | 5,000 | **404,267 msg/s** | 5.77 ms | 10.89 ms | 11.08 ms |
| 100 clients | 100 | 10,000 | **501,440 msg/s** | 10.67 ms | 17.66 ms | 18.14 ms |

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

The integration test suite (`tests/integration.rs`) validates security headers, username/password validation, `MAX_USERS` registration cap (`503`), duplicate conflicts (`409`), bcrypt login (`200`/`401`), unauthorized WebSocket rejection (`401`), multi-tab online presence tracking & disconnect cleanup, server-side anti-spoofing over RFC 6455 WebSockets, 500-message history / 10,000-message rolling SQLite pruning, per-socket WebSocket rate limiting, and `X-Forwarded-For` proxy rate-limit isolation (`429`).

```bash
cargo clippy --all-targets -- -D warnings
cargo test --all-targets
```

---

## Deployment

The container reads `PORT`, `DATABASE_URL`, `JWT_SECRET`, and `MAX_USERS` from environment variables and exposes `GET /health` for liveness/readiness probes.

- **Render / Railway:** Connect this repository, select the included `Dockerfile`, set `JWT_SECRET` as a secret env var, and set Health Check Path to `/health`.
- **Fly.io:** Run `fly launch` (auto-detects `Dockerfile`), attach a volume mounted at `/data`, and set `fly secrets set JWT_SECRET=...`.

---

## Project Structure

```text
.
├── src/
│   ├── lib.rs             # Router, security headers, SQLite WAL init, SmartIp rate limiter
│   ├── main.rs            # Binary entrypoint (env config & TCP listener)
│   ├── state.rs           # Shared AppState (broadcast channel, DB pool, online presence map)
│   └── handlers.rs        # Auth (spawn_blocking bcrypt), WS loop, presence guard, DB pruning
├── tests/
│   └── integration.rs     # 10 end-to-end HTTP, WebSocket, presence, pruning & security tests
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
