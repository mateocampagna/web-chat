//! End-to-end WebSocket concurrent fan-out and SQLite persistence load benchmark.
//!
//! Run with:
//!     cargo run --release --example bench

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use chrono::Utc;
use jsonwebtoken::{encode, EncodingKey, Header};
use serde::Serialize;
use serde_json::json;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{broadcast, Barrier, Mutex};
use web_chat::{build_app, init_db, state::AppState, BROADCAST_CHANNEL_SIZE};

const BENCH_SECRET: &str = "benchmark-secret-key-minimum-32-bytes-long";

#[derive(Serialize)]
struct Claims {
    sub: String,
    exp: usize,
}

fn mint_token(user: &str) -> String {
    let claims = Claims {
        sub: user.to_string(),
        exp: (Utc::now() + chrono::Duration::hours(1)).timestamp() as usize,
    };
    encode(
        &Header::default(),
        &claims,
        &EncodingKey::from_secret(BENCH_SECRET.as_bytes()),
    )
    .unwrap()
}

struct BenchWs {
    stream: TcpStream,
    buf: Vec<u8>,
}

impl BenchWs {
    async fn connect(addr: SocketAddr, token: &str) -> Self {
        let mut stream = TcpStream::connect(addr).await.unwrap();
        stream.set_nodelay(true).ok();
        let req = format!(
            "GET /ws?token={token} HTTP/1.1\r\n\
             Host: {addr}\r\n\
             Upgrade: websocket\r\n\
             Connection: Upgrade\r\n\
             Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\
             Sec-WebSocket-Version: 13\r\n\r\n"
        );
        stream.write_all(req.as_bytes()).await.unwrap();

        let mut buf = Vec::new();
        let header_end = loop {
            let mut chunk = [0u8; 1024];
            let n = stream.read(&mut chunk).await.unwrap();
            buf.extend_from_slice(&chunk[..n]);
            if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                break pos + 4;
            }
        };
        let leftover = buf.split_off(header_end);
        Self {
            stream,
            buf: leftover,
        }
    }

    async fn send_text(&mut self, text: &str) {
        let payload = text.as_bytes();
        let mut frame = Vec::with_capacity(payload.len() + 14);
        frame.push(0x81);
        if payload.len() < 126 {
            frame.push(0x80 | (payload.len() as u8));
        } else {
            frame.push(0x80 | 126);
            frame.extend_from_slice(&(payload.len() as u16).to_be_bytes());
        }
        let mask = [0x2au8, 0x3b, 0x4c, 0x5d];
        frame.extend_from_slice(&mask);
        for (i, b) in payload.iter().enumerate() {
            frame.push(b ^ mask[i % 4]);
        }
        self.stream.write_all(&frame).await.unwrap();
    }

    async fn read_exact(&mut self, count: usize) -> Vec<u8> {
        while self.buf.len() < count {
            let mut chunk = [0u8; 4096];
            let n = self.stream.read(&mut chunk).await.unwrap();
            self.buf.extend_from_slice(&chunk[..n]);
        }
        self.buf.drain(..count).collect()
    }

    async fn recv_chat_json(&mut self) -> serde_json::Value {
        loop {
            let header = self.read_exact(2).await;
            let opcode = header[0] & 0x0f;
            let mut len = (header[1] & 0x7f) as usize;
            if len == 126 {
                let ext = self.read_exact(2).await;
                len = u16::from_be_bytes([ext[0], ext[1]]) as usize;
            } else if len == 127 {
                let ext = self.read_exact(8).await;
                len = u64::from_be_bytes(ext.try_into().unwrap()) as usize;
            }
            let payload = self.read_exact(len).await;
            if opcode == 0x01 {
                if let Ok(text) = String::from_utf8(payload) {
                    if let Ok(val) = serde_json::from_str::<serde_json::Value>(&text) {
                        if val["type"] == "message" {
                            return val;
                        }
                    }
                }
            }
        }
    }
}

async fn run_scenario(clients: usize, messages_sent: usize, db_path: &str) {
    let _ = std::fs::remove_file(db_path);
    let _ = std::fs::remove_file(format!("{db_path}-wal"));
    let _ = std::fs::remove_file(format!("{db_path}-shm"));

    let db_url = format!("sqlite://{db_path}?mode=rwc");
    let db = init_db(&db_url).await.unwrap();
    let (tx, _rx) = broadcast::channel(BROADCAST_CHANNEL_SIZE.max((clients + messages_sent) * 2));
    let mut state = AppState::new(tx, db, BENCH_SECRET.to_string());
    state.ws_rate_limit = false; // Disable human typing throttle for raw load test
    let app = build_app(state, false);

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        axum::serve(
            listener,
            app.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await
        .unwrap();
    });

    let ready = Arc::new(Barrier::new(clients + 1));
    let latencies_us: Arc<Mutex<Vec<u64>>> =
        Arc::new(Mutex::new(Vec::with_capacity(clients * messages_sent)));
    let origin = Instant::now();

    let mut handles = Vec::with_capacity(clients);
    for id in 0..clients {
        let token = mint_token(&format!("user{id}"));
        let ready = ready.clone();
        let latencies = latencies_us.clone();
        handles.push(tokio::spawn(async move {
            let mut ws = BenchWs::connect(addr, &token).await;
            ready.wait().await;
            let mut local_lat = Vec::with_capacity(messages_sent);
            for _ in 0..messages_sent {
                let val = ws.recv_chat_json().await;
                let now_us = origin.elapsed().as_micros() as u64;
                if let Some(sent_us) = val["ts_us"].as_u64() {
                    local_lat.push(now_us.saturating_sub(sent_us));
                }
            }
            latencies.lock().await.extend(local_lat);
        }));
    }

    let sender_token = mint_token("sender");
    let mut sender = BenchWs::connect(addr, &sender_token).await;
    ready.wait().await;

    tokio::time::sleep(Duration::from_millis(30)).await;

    let start = Instant::now();
    for i in 0..messages_sent {
        let ts_us = origin.elapsed().as_micros() as u64;
        let payload = json!({
            "msg": format!("benchmark payload #{i}"),
            "ts_us": ts_us
        })
        .to_string();
        sender.send_text(&payload).await;
    }

    for h in handles {
        h.await.unwrap();
    }
    let elapsed = start.elapsed();

    server.abort();
    let _ = std::fs::remove_file(db_path);
    let _ = std::fs::remove_file(format!("{db_path}-wal"));
    let _ = std::fs::remove_file(format!("{db_path}-shm"));

    let mut lats = latencies_us.lock().await;
    lats.sort_unstable();
    let total_delivered = clients * messages_sent;
    let throughput = total_delivered as f64 / elapsed.as_secs_f64();
    let p50 = lats[lats.len() * 50 / 100] as f64 / 1000.0;
    let p95 = lats[lats.len() * 95 / 100] as f64 / 1000.0;
    let p99 = lats[lats.len() * 99 / 100] as f64 / 1000.0;

    println!(
        "| {:>3} clients | {:>4} msgs | {:>7} deliveries | {:>9.0} msg/s | {:>6.2} ms | {:>6.2} ms | {:>6.2} ms |",
        clients, messages_sent, total_delivered, throughput, p50, p95, p99
    );
}

#[tokio::main]
async fn main() {
    println!("web-chat Concurrent WebSocket Fan-Out + SQLite (WAL) Benchmark");
    println!("| Concurrency | Sent | Total Deliveries | Throughput | p50 Latency | p95 Latency | p99 Latency |");
    println!("|---:|---:|---:|---:|---:|---:|---:|");

    run_scenario(10, 100, "/tmp/web_chat_bench_10.db").await;
    run_scenario(50, 100, "/tmp/web_chat_bench_50.db").await;
    run_scenario(100, 100, "/tmp/web_chat_bench_100.db").await;
}
