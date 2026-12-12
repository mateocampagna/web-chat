use std::sync::LazyLock;
use std::time::Instant;

use axum::{
    extract::{
        ws::{Message, WebSocket, WebSocketUpgrade},
        Query, State,
    },
    http::{header::CONTENT_TYPE, StatusCode},
    response::{Html, IntoResponse, Response},
    Json,
};
use bcrypt::{hash, verify, DEFAULT_COST};
use chrono::{Duration, Local, Utc};
use futures::{sink::SinkExt, stream::StreamExt};
use jsonwebtoken::{decode, encode, DecodingKey, EncodingKey, Header, Validation};
use serde::{Deserialize, Serialize};
use serde_json::json;
use sqlx::{Pool, Row, Sqlite};
use tracing::{error, warn};

use crate::state::AppState;

// Security & validation constants
const JWT_EXPIRATION_HOURS: i64 = 24;
const MAX_MESSAGE_LENGTH: usize = 4096;
const MIN_USERNAME_LENGTH: usize = 2;
const MAX_USERNAME_LENGTH: usize = 24;
const MIN_PASSWORD_LENGTH: usize = 4;
const MAX_PASSWORD_LENGTH: usize = 72; // bcrypt silently truncates past 72 bytes
const USER_COLOR_COUNT: u32 = 8;

// Per-connection WebSocket token bucket (prevents message flood DoS)
const WS_BUCKET_CAPACITY: f64 = 5.0;
const WS_REFILL_PER_SEC: f64 = 3.0; // ~1 msg every 333ms sustained, bursts up to 5

// Precomputed dummy bcrypt hash used when a username does not exist,
// mitigating username enumeration via login response timing.
static DUMMY_BCRYPT_HASH: LazyLock<String> =
    LazyLock::new(|| hash("dummy-timing-equalization-password", DEFAULT_COST).unwrap());

struct WsTokenBucket {
    tokens: f64,
    last_refill: Instant,
}

impl WsTokenBucket {
    fn new() -> Self {
        Self {
            tokens: WS_BUCKET_CAPACITY,
            last_refill: Instant::now(),
        }
    }

    fn allow(&mut self) -> bool {
        let now = Instant::now();
        let elapsed = now.duration_since(self.last_refill).as_secs_f64();
        self.last_refill = now;
        self.tokens = (self.tokens + elapsed * WS_REFILL_PER_SEC).min(WS_BUCKET_CAPACITY);
        if self.tokens >= 1.0 {
            self.tokens -= 1.0;
            true
        } else {
            false
        }
    }
}

/// RAII guard guaranteeing online presence is decremented and broadcast even on abrupt disconnect.
struct PresenceGuard {
    state: AppState,
    username: String,
}

impl PresenceGuard {
    fn new(state: AppState, username: String) -> (Self, Vec<String>) {
        let users = state.user_connected(&username);
        (Self { state, username }, users)
    }
}

impl Drop for PresenceGuard {
    fn drop(&mut self) {
        let users = self.state.user_disconnected(&self.username);
        let payload = presence_payload(&users);
        let _ = self.state.tx.send(payload);
    }
}

fn presence_payload(users: &[String]) -> String {
    json!({
        "type": "presence",
        "users": users
    })
    .to_string()
}

/// Validates normalized username characters: 2..=24 ASCII alphanumerics, `_`, or `-`.
pub fn is_valid_username(username: &str) -> bool {
    let len = username.len();
    (MIN_USERNAME_LENGTH..=MAX_USERNAME_LENGTH).contains(&len)
        && username
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-')
}

/// Computes a deterministic CSS color class from a username.
pub fn compute_user_color(username: &str) -> String {
    let color_num = username
        .bytes()
        .fold(0u32, |acc, b| acc.wrapping_add(b as u32))
        % USER_COLOR_COUNT
        + 1;
    format!("user-color-{color_num}")
}

/// Retains only the most recent `retention_limit` messages in SQLite using an O(log N) PK lookup.
pub async fn prune_old_messages(db: &Pool<Sqlite>, retention_limit: i64) {
    if retention_limit <= 0 {
        return;
    }
    if let Err(e) = sqlx::query(
        "DELETE FROM messages \
         WHERE id <= (SELECT id FROM messages ORDER BY id DESC LIMIT 1 OFFSET ?)",
    )
    .bind(retention_limit)
    .execute(db)
    .await
    {
        error!(error = %e, "Failed to prune old messages");
    }
}

// Health check
pub async fn health_handler() -> impl IntoResponse {
    (StatusCode::OK, Json(json!({ "status": "ok" })))
}

// Static assets
pub async fn html_handler() -> Html<&'static str> {
    Html(include_str!("../index.html"))
}

pub async fn css_handler() -> impl IntoResponse {
    (
        [(CONTENT_TYPE, "text/css; charset=utf-8")],
        include_str!("../style.css"),
    )
}

pub async fn js_handler() -> impl IntoResponse {
    (
        [(CONTENT_TYPE, "application/javascript; charset=utf-8")],
        include_str!("../client.js"),
    )
}

pub async fn chat_html_handler() -> Html<&'static str> {
    Html(include_str!("../chat.html"))
}

// WebSocket
pub async fn ws_handler(
    ws: WebSocketUpgrade,
    State(state): State<AppState>,
    Query(query): Query<WsQuery>,
) -> Result<Response, StatusCode> {
    let token_data = decode::<Claims>(
        &query.token,
        &DecodingKey::from_secret(state.jwt_secret.as_bytes()),
        &Validation::default(),
    );

    match token_data {
        Ok(data) => {
            let verified_username = data.claims.sub;
            Ok(ws.on_upgrade(move |socket| socket_handle(socket, state, verified_username)))
        }
        Err(_) => {
            warn!("Unauthorized WebSocket connection attempt");
            Err(StatusCode::UNAUTHORIZED)
        }
    }
}

async fn socket_handle(socket: WebSocket, state: AppState, verified_username: String) {
    let (mut sender, mut receiver) = socket.split();
    let user_color = compute_user_color(&verified_username);

    // Register presence (automatically cleaned up and broadcast on Drop)
    let (_presence_guard, online_users) =
        PresenceGuard::new(state.clone(), verified_username.clone());
    let initial_presence = presence_payload(&online_users);

    // Notify existing subscribers, then subscribe before reading history so no live messages are missed
    let _ = state.tx.send(initial_presence.clone());
    let mut rx = state.tx.subscribe();

    // Send current presence snapshot immediately to this client
    if sender
        .send(Message::Text(initial_presence.into()))
        .await
        .is_err()
    {
        return;
    }

    // 1. Load latest history (up to state.history_limit, default 500)
    match sqlx::query(
        "SELECT name, msg, color, strftime('%H:%M', datetime(created_at, 'localtime')) as time \
         FROM messages ORDER BY id DESC LIMIT ?",
    )
    .bind(state.history_limit)
    .fetch_all(&state.db)
    .await
    {
        Ok(history) => {
            for row in history.into_iter().rev() {
                let name: String = row.get("name");
                let msg: String = row.get("msg");
                let time: String = row.try_get("time").unwrap_or_default();
                let color: String = row
                    .try_get("color")
                    .unwrap_or_else(|_| "user-color-1".to_string());

                let msg_json = json!({
                    "type": "message",
                    "name": name,
                    "msg": msg,
                    "time": time,
                    "color": color
                });
                if sender
                    .send(Message::Text(msg_json.to_string().into()))
                    .await
                    .is_err()
                {
                    return;
                }
            }
        }
        Err(e) => error!(error = %e, "Failed to load message history"),
    }

    let mut bucket = WsTokenBucket::new();

    // 2. Real-time message loop
    loop {
        tokio::select! {
            incoming = receiver.next() => {
                let msg = match incoming {
                    Some(Ok(msg)) => msg,
                    Some(Err(_)) | None => break,
                };
                if let Message::Close(_) = msg {
                    break;
                }
                if let Ok(msg_text) = msg.to_text() {
                    if msg_text.len() > MAX_MESSAGE_LENGTH {
                        continue;
                    }

                    if state.ws_rate_limit && !bucket.allow() {
                        warn!(username = %verified_username, "WebSocket message rate limit exceeded");
                        let notice = json!({
                            "type": "system",
                            "msg": "Slow down — you are sending messages too fast."
                        });
                        let _ = sender.send(Message::Text(notice.to_string().into())).await;
                        continue;
                    }

                    if let Ok(mut parsed) = serde_json::from_str::<serde_json::Value>(msg_text) {
                        if let Some(text) = parsed["msg"].as_str().map(str::to_owned) {
                            if text.trim().is_empty() {
                                continue;
                            }

                            // Enforce type, identity, color, and server timestamp strictly server-side
                            parsed["type"] = json!("message");
                            parsed["name"] = json!(verified_username);
                            parsed["color"] = json!(user_color);
                            parsed["time"] = json!(Local::now().format("%H:%M").to_string());

                            match sqlx::query(
                                "INSERT INTO messages (name, msg, color) VALUES (?, ?, ?)"
                            )
                                .bind(&verified_username)
                                .bind(&text)
                                .bind(&user_color)
                                .execute(&state.db)
                                .await
                            {
                                Ok(res) => {
                                    // Prune whenever rowid crosses retention limit
                                    if res.last_insert_rowid() > state.db_retention_limit {
                                        prune_old_messages(&state.db, state.db_retention_limit).await;
                                    }
                                }
                                Err(e) => error!(error = %e, "Failed to persist message"),
                            }

                            let _ = state.tx.send(parsed.to_string());
                        }
                    }
                }
            }
            msg = rx.recv() => {
                match msg {
                    Ok(msg) => {
                        if sender.send(Message::Text(msg.into())).await.is_err() {
                            break;
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(n)) => {
                        warn!(username = %verified_username, skipped = n, "Broadcast receiver lagged");
                    }
                    Err(_) => break,
                }
            }
            else => break,
        }
    }
}

// Types
#[derive(Deserialize)]
pub struct AuthPayload {
    pub username: String,
    pub password: String,
}

#[derive(Deserialize)]
pub struct WsQuery {
    pub token: String,
}

#[derive(Serialize, Deserialize)]
pub struct AuthResponse {
    pub message: String,
    pub token: Option<String>,
}

#[derive(Debug, Serialize, Deserialize)]
struct Claims {
    sub: String,
    exp: usize,
}

// Auth
pub async fn register_handler(
    State(state): State<AppState>,
    Json(payload): Json<AuthPayload>,
) -> Result<(StatusCode, Json<AuthResponse>), (StatusCode, Json<AuthResponse>)> {
    let username_normalized = payload.username.trim().to_lowercase();

    if !is_valid_username(&username_normalized) {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(AuthResponse {
                message: "Username must be 2-24 chars (a-z, 0-9, _ or -)".into(),
                token: None,
            }),
        ));
    }

    let pw_len = payload.password.len();
    if !(MIN_PASSWORD_LENGTH..=MAX_PASSWORD_LENGTH).contains(&pw_len) {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(AuthResponse {
                message: "Password must be between 4 and 72 characters".into(),
                token: None,
            }),
        ));
    }

    // Hard cap on total registered accounts to protect demo DB capacity
    let user_count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM users")
        .fetch_one(&state.db)
        .await
        .map_err(|_| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(AuthResponse {
                    message: "Database error".into(),
                    token: None,
                }),
            )
        })?;

    if user_count >= state.max_users {
        return Err((
            StatusCode::SERVICE_UNAVAILABLE,
            Json(AuthResponse {
                message: "Registration limit reached".into(),
                token: None,
            }),
        ));
    }

    // Offload CPU-heavy bcrypt hashing from Tokio async worker threads
    let password = payload.password;
    let hashed_password = tokio::task::spawn_blocking(move || hash(&password, DEFAULT_COST))
        .await
        .map_err(|_| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(AuthResponse {
                    message: "Internal error hashing password".into(),
                    token: None,
                }),
            )
        })?
        .map_err(|_| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(AuthResponse {
                    message: "Internal error hashing password".into(),
                    token: None,
                }),
            )
        })?;

    let result = sqlx::query("INSERT INTO users (username, password_hash) VALUES (?, ?)")
        .bind(&username_normalized)
        .bind(&hashed_password)
        .execute(&state.db)
        .await;

    match result {
        Ok(_) => Ok((
            StatusCode::CREATED,
            Json(AuthResponse {
                message: "User registered successfully".into(),
                token: None,
            }),
        )),
        Err(_) => Err((
            StatusCode::CONFLICT,
            Json(AuthResponse {
                message: "Username already exists".into(),
                token: None,
            }),
        )),
    }
}

pub async fn login_handler(
    State(state): State<AppState>,
    Json(payload): Json<AuthPayload>,
) -> Result<(StatusCode, Json<AuthResponse>), (StatusCode, Json<AuthResponse>)> {
    let username_normalized = payload.username.trim().to_lowercase();

    let user_row = sqlx::query("SELECT password_hash FROM users WHERE username = ?")
        .bind(&username_normalized)
        .fetch_optional(&state.db)
        .await
        .map_err(|_| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(AuthResponse {
                    message: "Database error".into(),
                    token: None,
                }),
            )
        })?;

    let (user_exists, target_hash) = match user_row {
        Some(row) => (true, row.get::<String, _>("password_hash")),
        None => (false, DUMMY_BCRYPT_HASH.clone()),
    };

    // Always run bcrypt verification off-thread to keep timing uniform and avoid blocking Tokio
    let password = payload.password;
    let password_matches =
        tokio::task::spawn_blocking(move || verify(&password, &target_hash).unwrap_or(false))
            .await
            .unwrap_or(false);

    if user_exists && password_matches {
        let expiration = Utc::now()
            .checked_add_signed(Duration::hours(JWT_EXPIRATION_HOURS))
            .expect("Valid timestamp")
            .timestamp() as usize;

        let claims = Claims {
            sub: username_normalized,
            exp: expiration,
        };

        let token = encode(
            &Header::default(),
            &claims,
            &EncodingKey::from_secret(state.jwt_secret.as_bytes()),
        )
        .map_err(|_| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(AuthResponse {
                    message: "Failed to generate token".into(),
                    token: None,
                }),
            )
        })?;

        return Ok((
            StatusCode::OK,
            Json(AuthResponse {
                message: "Login successful".into(),
                token: Some(token),
            }),
        ));
    }

    Err((
        StatusCode::UNAUTHORIZED,
        Json(AuthResponse {
            message: "Invalid credentials".into(),
            token: None,
        }),
    ))
}
