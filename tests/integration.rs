use std::net::SocketAddr;
use std::time::Duration;

use serde_json::{json, Value};
use sqlx::{Pool, Sqlite};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::broadcast;
use web_chat::{
    build_app,
    handlers::{compute_user_color, is_valid_username},
    init_db,
    state::AppState,
    BROADCAST_CHANNEL_SIZE,
};

const TEST_SECRET: &str = "integration-test-secret-key-at-least-32-bytes";

async fn spawn_custom_server<F>(enable_rate_limit: bool, configure: F) -> (SocketAddr, Pool<Sqlite>)
where
    F: FnOnce(&mut AppState),
{
    let db = init_db("sqlite::memory:")
        .await
        .expect("Failed to initialize in-memory SQLite");
    let (tx, _rx) = broadcast::channel(BROADCAST_CHANNEL_SIZE);
    let mut state = AppState::new(tx, db.clone(), TEST_SECRET.to_string());
    configure(&mut state);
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

    (addr, db)
}

async fn spawn_test_server(enable_rate_limit: bool) -> SocketAddr {
    spawn_custom_server(enable_rate_limit, |_| {}).await.0
}

async fn http_request_with_headers(
    addr: SocketAddr,
    method: &str,
    path: &str,
    body: Option<&str>,
    extra_headers: &[(&str, &str)],
) -> (u16, String, String) {
    let mut stream = TcpStream::connect(addr).await.unwrap();
    let payload = body.unwrap_or("");
    let mut extra = String::new();
    for (k, v) in extra_headers {
        extra.push_str(&format!("{k}: {v}\r\n"));
    }
    let req = if body.is_some() {
        format!(
            "{method} {path} HTTP/1.1\r\nHost: {addr}\r\n{extra}Content-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
            payload.len()
        )
    } else {
        format!("{method} {path} HTTP/1.1\r\nHost: {addr}\r\n{extra}Connection: close\r\n\r\n")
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

    (status, head.to_lowercase(), body_part.to_string())
}

async fn http_request(
    addr: SocketAddr,
    method: &str,
    path: &str,
    body: Option<&str>,
) -> (u16, String) {
    let (status, _, body) = http_request_with_headers(addr, method, path, body, &[]).await;
    (status, body)
}

async fn register_and_login(addr: SocketAddr, user: &str, pass: &str) -> String {
    let body = json!({ "username": user, "password": pass }).to_string();
    let (status, _) = http_request(addr, "POST", "/register", Some(&body)).await;
    assert_eq!(status, 201);

    let (status, login_body) = http_request(addr, "POST", "/login", Some(&body)).await;
    assert_eq!(status, 200);
    serde_json::from_str::<Value>(&login_body).unwrap()["token"]
        .as_str()
        .unwrap()
        .to_string()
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
        frame.push(0x81);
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

    async fn recv_json(&mut self) -> Value {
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
                let text = String::from_utf8(payload).unwrap();
                return serde_json::from_str(&text).unwrap();
            }
        }
    }

    async fn recv_next_of_type(&mut self, expected_type: &str) -> Value {
        tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                let val = self.recv_json().await;
                if val["type"] == expected_type {
                    return val;
                }
            }
        })
        .await
        .expect("Timed out waiting for expected WebSocket event")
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

#[test]
fn username_validation_rejects_unsafe_inputs() {
    assert!(is_valid_username("alice"));
    assert!(is_valid_username("mateo_01"));
    assert!(is_valid_username("dev-2"));
    assert!(!is_valid_username("a"));
    assert!(!is_valid_username("<script>"));
    assert!(!is_valid_username("bad name"));
    assert!(!is_valid_username("this_username_is_definitely_too_long_25"));
}

#[tokio::test]
async fn health_endpoint_returns_ok_with_security_headers() {
    let addr = spawn_test_server(false).await;
    let (status, headers, body) = http_request_with_headers(addr, "GET", "/health", None, &[]).await;
    assert_eq!(status, 200);
    assert!(headers.contains("x-content-type-options: nosniff"));
    assert!(headers.contains("x-frame-options: deny"));
    assert!(headers.contains("referrer-policy: no-referrer"));
    let parsed: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(parsed["status"], "ok");
}

#[tokio::test]
async fn auth_flow_validation_conflict_and_login() {
    let addr = spawn_test_server(false).await;

    // Invalid username rejected with 400
    let (status, _) = http_request(
        addr,
        "POST",
        "/register",
        Some(r#"{"username":"<bad>","password":"strong-password"}"#),
    )
    .await;
    assert_eq!(status, 400);

    // Short password rejected with 400
    let (status, _) = http_request(
        addr,
        "POST",
        "/register",
        Some(r#"{"username":"alice","password":"123"}"#),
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

    // Valid login returns 200 and JWT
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
async fn max_users_cap_prevents_registration_flood() {
    let (addr, _) = spawn_custom_server(false, |s| s.max_users = 2).await;

    let (s1, _) = http_request(
        addr,
        "POST",
        "/register",
        Some(r#"{"username":"user1","password":"password1"}"#),
    )
    .await;
    let (s2, _) = http_request(
        addr,
        "POST",
        "/register",
        Some(r#"{"username":"user2","password":"password2"}"#),
    )
    .await;
    let (s3, _) = http_request(
        addr,
        "POST",
        "/register",
        Some(r#"{"username":"user3","password":"password3"}"#),
    )
    .await;

    assert_eq!(s1, 201);
    assert_eq!(s2, 201);
    assert_eq!(s3, 503);
}

#[tokio::test]
async fn websocket_rejects_invalid_token() {
    let addr = spawn_test_server(false).await;
    let res = MiniWsClient::connect(addr, "not-a-valid-jwt").await;
    assert!(matches!(res, Err(401)));
}

#[tokio::test]
async fn websocket_presence_tracks_multi_tab_and_disconnect() {
    let addr = spawn_test_server(false).await;
    let alice_token = register_and_login(addr, "alice", "pass123").await;
    let bob_token = register_and_login(addr, "bob", "pass456").await;

    let mut alice_tab1 = MiniWsClient::connect(addr, &alice_token).await.unwrap();
    let p1 = alice_tab1.recv_next_of_type("presence").await;
    assert_eq!(p1["users"], json!(["alice"]));

    let mut bob_ws = MiniWsClient::connect(addr, &bob_token).await.unwrap();
    let p2 = bob_ws.recv_next_of_type("presence").await;
    assert_eq!(p2["users"], json!(["alice", "bob"]));

    // Alice opens a second tab — deduplicated list remains ["alice", "bob"]
    let alice_tab2 = MiniWsClient::connect(addr, &alice_token).await.unwrap();
    let p3 = bob_ws.recv_next_of_type("presence").await;
    assert_eq!(p3["users"], json!(["alice", "bob"]));

    // Closing one of Alice's tabs must keep Alice online
    drop(alice_tab2);
    let p4 = bob_ws.recv_next_of_type("presence").await;
    assert_eq!(p4["users"], json!(["alice", "bob"]));

    // Closing Alice's last tab removes Alice from online users
    drop(alice_tab1);
    let p5 = bob_ws.recv_next_of_type("presence").await;
    assert_eq!(p5["users"], json!(["bob"]));
}

#[tokio::test]
async fn websocket_anti_spoofing_history_limit_and_db_retention_pruning() {
    let (addr, db) = spawn_custom_server(false, |s| {
        s.history_limit = 3;
        s.db_retention_limit = 5;
        s.ws_rate_limit = false;
    })
    .await;

    let alice_token = register_and_login(addr, "alice", "pass123").await;
    let bob_token = register_and_login(addr, "bob", "pass456").await;

    let mut alice_ws = MiniWsClient::connect(addr, &alice_token).await.unwrap();
    let mut bob_ws = MiniWsClient::connect(addr, &bob_token).await.unwrap();

    // Send 8 messages with spoofed identity/color
    for i in 1..=8 {
        let payload = json!({
            "name": "admin",
            "color": "user-color-99",
            "msg": format!("msg-{i}")
        })
        .to_string();
        alice_ws.send_text(&payload).await;
        let received = bob_ws.recv_next_of_type("message").await;
        assert_eq!(received["name"], "alice");
        assert_eq!(received["color"], compute_user_color("alice"));
        assert_eq!(received["msg"], format!("msg-{i}"));
    }

    // DB must have pruned down to exactly db_retention_limit (5)
    let row_count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM messages")
        .fetch_one(&db)
        .await
        .unwrap();
    assert_eq!(row_count, 5);

    // Newly connecting client must receive only history_limit (3) latest messages in order: 6, 7, 8
    let mut bob_reconnected = MiniWsClient::connect(addr, &bob_token).await.unwrap();
    let _presence = bob_reconnected.recv_next_of_type("presence").await;

    let mut replayed = Vec::new();
    for _ in 0..3 {
        let m = bob_reconnected.recv_next_of_type("message").await;
        replayed.push(m["msg"].as_str().unwrap().to_string());
    }
    assert_eq!(replayed, vec!["msg-6", "msg-7", "msg-8"]);
}

#[tokio::test]
async fn websocket_per_socket_rate_limit_blocks_spam() {
    let addr = spawn_test_server(false).await;
    let token = register_and_login(addr, "spammer", "pass123").await;
    let mut ws = MiniWsClient::connect(addr, &token).await.unwrap();
    let _presence = ws.recv_next_of_type("presence").await;

    for i in 0..8 {
        let payload = json!({ "msg": format!("burst-{i}") }).to_string();
        ws.send_text(&payload).await;
    }

    let warning = ws.recv_next_of_type("system").await;
    assert!(warning["msg"]
        .as_str()
        .is_some_and(|m| m.to_lowercase().contains("slow down")));
}

#[tokio::test]
async fn rate_limiter_isolates_forwarded_ips_behind_proxy() {
    let addr = spawn_test_server(true).await;

    let mut got_429 = false;
    for _ in 0..13 {
        let (status, _, _) = http_request_with_headers(
            addr,
            "POST",
            "/login",
            Some(r#"{"username":"nobody","password":"bad"}"#),
            &[("X-Forwarded-For", "203.0.113.10")],
        )
        .await;
        if status == 429 {
            got_429 = true;
            break;
        }
    }
    assert!(got_429, "Expected HTTP 429 for abusive forwarded IP");

    // A different client IP behind the same reverse proxy must NOT be blocked
    let (other_status, _, _) = http_request_with_headers(
        addr,
        "POST",
        "/login",
        Some(r#"{"username":"nobody","password":"bad"}"#),
        &[("X-Forwarded-For", "203.0.113.20")],
    )
    .await;
    assert_eq!(other_status, 401);
}
