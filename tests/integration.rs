use std::net::SocketAddr;
use std::time::Duration;

use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::broadcast;
use web_chat::{
    build_app,
    handlers::compute_user_color,
    init_db,
    state::AppState,
    BROADCAST_CHANNEL_SIZE,
};

const TEST_SECRET: &str = "integration-test-secret-key-at-least-32-bytes";

async fn spawn_test_server(enable_rate_limit: bool) -> SocketAddr {
    let db = init_db("sqlite::memory:")
        .await
        .expect("Failed to initialize in-memory SQLite");
    let (tx, _rx) = broadcast::channel(BROADCAST_CHANNEL_SIZE);
    let state = AppState {
        tx,
        db,
        jwt_secret: TEST_SECRET.to_string(),
    };
    let app = build_app(state, enable_rate_limit);

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    tokio::spawn(async move {
        axum::serve(
            listener,
            app.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await
        .unwrap();
    });

    addr
}

async fn http_request(
    addr: SocketAddr,
    method: &str,
    path: &str,
    body: Option<&str>,
) -> (u16, String) {
    let mut stream = TcpStream::connect(addr).await.unwrap();
    let payload = body.unwrap_or("");
    let req = if body.is_some() {
        format!(
            "{method} {path} HTTP/1.1\r\nHost: {addr}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
            payload.len()
        )
    } else {
        format!("{method} {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n")
    };

    stream.write_all(req.as_bytes()).await.unwrap();
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).await.unwrap();
    let text = String::from_utf8_lossy(&raw).to_string();

    let (head, body_part) = text.split_once("\r\n\r\n").unwrap_or((&text, ""));
    let status = head
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|code| code.parse::<u16>().ok())
        .unwrap_or(0);

    (status, body_part.to_string())
}

struct MiniWsClient {
    stream: TcpStream,
    buf: Vec<u8>,
}

impl MiniWsClient {
    async fn connect(addr: SocketAddr, token: &str) -> Result<Self, u16> {
        let mut stream = TcpStream::connect(addr).await.unwrap();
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
            assert!(n > 0, "Connection closed before HTTP upgrade response");
            buf.extend_from_slice(&chunk[..n]);
            if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                break pos + 4;
            }
        };

        let head = String::from_utf8_lossy(&buf[..header_end]);
        let status = head
            .lines()
            .next()
            .and_then(|l| l.split_whitespace().nth(1))
            .and_then(|c| c.parse::<u16>().ok())
            .unwrap_or(0);

        if status != 101 {
            return Err(status);
        }

        let leftover = buf.split_off(header_end);
        Ok(Self {
            stream,
            buf: leftover,
        })
    }

    async fn send_text(&mut self, text: &str) {
        let payload = text.as_bytes();
        let mut frame = Vec::with_capacity(payload.len() + 14);
        frame.push(0x81); // FIN + Text frame
        if payload.len() < 126 {
            frame.push(0x80 | (payload.len() as u8));
        } else if payload.len() <= u16::MAX as usize {
            frame.push(0x80 | 126);
            frame.extend_from_slice(&(payload.len() as u16).to_be_bytes());
        } else {
            frame.push(0x80 | 127);
            frame.extend_from_slice(&(payload.len() as u64).to_be_bytes());
        }
        let mask = [0x12u8, 0x34, 0x56, 0x78];
        frame.extend_from_slice(&mask);
        for (i, b) in payload.iter().enumerate() {
            frame.push(b ^ mask[i % 4]);
        }
        self.stream.write_all(&frame).await.unwrap();
    }

    async fn read_exact_buffered(&mut self, count: usize) -> Vec<u8> {
        while self.buf.len() < count {
            let mut chunk = [0u8; 4096];
            let n = self.stream.read(&mut chunk).await.unwrap();
            assert!(n > 0, "Unexpected EOF reading WebSocket frame");
            self.buf.extend_from_slice(&chunk[..n]);
        }
        self.buf.drain(..count).collect()
    }

    async fn recv_text(&mut self) -> String {
        loop {
            let header = self.read_exact_buffered(2).await;
            let opcode = header[0] & 0x0f;
            let masked = (header[1] & 0x80) != 0;
            let mut len = (header[1] & 0x7f) as usize;
            if len == 126 {
                let ext = self.read_exact_buffered(2).await;
                len = u16::from_be_bytes([ext[0], ext[1]]) as usize;
            } else if len == 127 {
                let ext = self.read_exact_buffered(8).await;
                len = u64::from_be_bytes(ext.try_into().unwrap()) as usize;
            }
            let mask = if masked {
                Some(self.read_exact_buffered(4).await)
            } else {
                None
            };
            let mut payload = self.read_exact_buffered(len).await;
            if let Some(m) = mask {
                for (i, b) in payload.iter_mut().enumerate() {
                    *b ^= m[i % 4];
                }
            }
            if opcode == 0x01 {
                return String::from_utf8(payload).unwrap();
            }
        }
    }
}

#[test]
fn deterministic_user_color_is_consistent_and_in_range() {
    let c1 = compute_user_color("alice");
    let c2 = compute_user_color("alice");
    assert_eq!(c1, c2);
    assert!(c1.starts_with("user-color-"));
    let idx: u32 = c1.trim_start_matches("user-color-").parse().unwrap();
    assert!((1..=8).contains(&idx));
}

#[tokio::test]
async fn health_endpoint_returns_ok() {
    let addr = spawn_test_server(false).await;
    let (status, body) = http_request(addr, "GET", "/health", None).await;
    assert_eq!(status, 200);
    let parsed: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(parsed["status"], "ok");
}

#[tokio::test]
async fn auth_flow_validation_conflict_and_login() {
    let addr = spawn_test_server(false).await;

    // Empty credentials rejected with 400
    let (status, _) = http_request(
        addr,
        "POST",
        "/register",
        Some(r#"{"username":"   ","password":""}"#),
    )
    .await;
    assert_eq!(status, 400);

    // Register succeeds with 201
    let (status, _) = http_request(
        addr,
        "POST",
        "/register",
        Some(r#"{"username":"Alice","password":"strong-password"}"#),
    )
    .await;
    assert_eq!(status, 201);

    // Case-insensitive duplicate returns 409 Conflict
    let (status, _) = http_request(
        addr,
        "POST",
        "/register",
        Some(r#"{"username":"alice","password":"another-password"}"#),
    )
    .await;
    assert_eq!(status, 409);

    // Wrong password returns 401
    let (status, _) = http_request(
        addr,
        "POST",
        "/login",
        Some(r#"{"username":"alice","password":"wrong-password"}"#),
    )
    .await;
    assert_eq!(status, 401);

    // Valid login returns 200 and a JWT token
    let (status, body) = http_request(
        addr,
        "POST",
        "/login",
        Some(r#"{"username":"alice","password":"strong-password"}"#),
    )
    .await;
    assert_eq!(status, 200);
    let parsed: Value = serde_json::from_str(&body).unwrap();
    assert!(parsed["token"].as_str().is_some_and(|t| !t.is_empty()));
}

#[tokio::test]
async fn websocket_rejects_invalid_token() {
    let addr = spawn_test_server(false).await;
    let res = MiniWsClient::connect(addr, "not-a-valid-jwt").await;
    assert!(matches!(res, Err(401)));
}

#[tokio::test]
async fn websocket_prevents_spoofing_broadcasts_and_persists_history() {
    let addr = spawn_test_server(false).await;

    for (user, pass) in [("alice", "pass123"), ("bob", "pass456")] {
        let body = json!({ "username": user, "password": pass }).to_string();
        let (status, _) = http_request(addr, "POST", "/register", Some(&body)).await;
        assert_eq!(status, 201);
    }

    let (_, alice_body) = http_request(
        addr,
        "POST",
        "/login",
        Some(r#"{"username":"alice","password":"pass123"}"#),
    )
    .await;
    let alice_token = serde_json::from_str::<Value>(&alice_body).unwrap()["token"]
        .as_str()
        .unwrap()
        .to_string();

    let (_, bob_body) = http_request(
        addr,
        "POST",
        "/login",
        Some(r#"{"username":"bob","password":"pass456"}"#),
    )
    .await;
    let bob_token = serde_json::from_str::<Value>(&bob_body).unwrap()["token"]
        .as_str()
        .unwrap()
        .to_string();

    let mut alice_ws = MiniWsClient::connect(addr, &alice_token)
        .await
        .expect("Alice WebSocket upgrade failed");
    let mut bob_ws = MiniWsClient::connect(addr, &bob_token)
        .await
        .expect("Bob WebSocket upgrade failed");

    // Attempt to spoof username and color from client
    alice_ws
        .send_text(r#"{"name":"admin","color":"user-color-99","msg":"hello secure world"}"#)
        .await;

    let bob_raw = tokio::time::timeout(Duration::from_secs(3), bob_ws.recv_text())
        .await
        .expect("Timed out waiting for broadcast");
    let bob_msg: Value = serde_json::from_str(&bob_raw).unwrap();

    assert_eq!(bob_msg["name"], "alice");
    assert_eq!(bob_msg["color"], compute_user_color("alice"));
    assert_eq!(bob_msg["msg"], "hello secure world");

    // New connection should receive persisted history automatically from SQLite
    let mut bob_reconnected = MiniWsClient::connect(addr, &bob_token)
        .await
        .expect("Reconnected client failed");
    let history_raw = tokio::time::timeout(Duration::from_secs(3), bob_reconnected.recv_text())
        .await
        .expect("Timed out waiting for SQLite history replay");
    let history_msg: Value = serde_json::from_str(&history_raw).unwrap();

    assert_eq!(history_msg["name"], "alice");
    assert_eq!(history_msg["msg"], "hello secure world");
}

#[tokio::test]
async fn rate_limiter_blocks_burst_overflow() {
    let addr = spawn_test_server(true).await;

    let mut got_429 = false;
    for _ in 0..8 {
        let (status, _) = http_request(
            addr,
            "POST",
            "/login",
            Some(r#"{"username":"nobody","password":"bad"}"#),
        )
        .await;
        if status == 429 {
            got_429 = true;
            break;
        }
    }

    assert!(
        got_429,
        "Expected HTTP 429 Too Many Requests after exceeding auth burst limit"
    );
}
