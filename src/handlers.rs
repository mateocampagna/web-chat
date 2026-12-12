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
use chrono::{Duration, Utc};
use futures::{sink::SinkExt, stream::StreamExt};
use jsonwebtoken::{decode, encode, DecodingKey, EncodingKey, Header, Validation};
use serde::{Deserialize, Serialize};
use serde_json::json;
use sqlx::Row;
use tracing::{error, warn};

use crate::state::AppState;

// Constants
const HISTORY_LIMIT: i64 = 100;
const JWT_EXPIRATION_HOURS: i64 = 24;
const MAX_MESSAGE_LENGTH: usize = 4096;
const MAX_USERNAME_LENGTH: usize = 32;
const USER_COLOR_COUNT: u32 = 8;

/// Computes a deterministic CSS color class from a username.
pub fn compute_user_color(username: &str) -> String {
    let color_num = username
        .bytes()
        .fold(0u32, |acc, b| acc.wrapping_add(b as u32))
        % USER_COLOR_COUNT
        + 1;
    format!("user-color-{color_num}")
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
    ([(CONTENT_TYPE, "text/css; charset=utf-8")], include_str!("../style.css"))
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

    // 1. Load recent message history
    match sqlx::query(
        "SELECT name, msg, color, strftime('%H:%M', datetime(created_at, 'localtime')) as time \
         FROM messages ORDER BY id DESC LIMIT ?",
    )
    .bind(HISTORY_LIMIT)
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

                let msg_json = json!({ "name": name, "msg": msg, "time": time, "color": color });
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

    let mut rx = state.tx.subscribe();

    // 2. Real-time message loop
    loop {
        tokio::select! {
            Some(Ok(msg)) = receiver.next() => {
                if let Ok(msg_text) = msg.to_text() {
                    if msg_text.len() > MAX_MESSAGE_LENGTH {
                        continue;
                    }

                    if let Ok(mut parsed) = serde_json::from_str::<serde_json::Value>(msg_text) {
                        // Enforce identity and color strictly server-side
                        parsed["name"] = json!(verified_username);
                        parsed["color"] = json!(user_color);

                        if let Some(text) = parsed["msg"].as_str() {
                            if text.trim().is_empty() {
                                continue;
                            }
                            if let Err(e) = sqlx::query(
                                "INSERT INTO messages (name, msg, color) VALUES (?, ?, ?)"
                            )
                                .bind(&verified_username)
                                .bind(text)
                                .bind(&user_color)
                                .execute(&state.db)
                                .await
                            {
                                error!(error = %e, "Failed to persist message");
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

    if username_normalized.is_empty()
        || username_normalized.len() > MAX_USERNAME_LENGTH
        || payload.password.trim().is_empty()
    {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(AuthResponse {
                message: "Invalid username or password".into(),
                token: None,
            }),
        ));
    }

    let hashed_password = hash(&payload.password, DEFAULT_COST).map_err(|_| {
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

    if let Some(row) = user_row {
        let stored_hash: String = row.get("password_hash");
        let is_valid = verify(&payload.password, &stored_hash).unwrap_or(false);

        if is_valid {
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
    }

    Err((
        StatusCode::UNAUTHORIZED,
        Json(AuthResponse {
            message: "Invalid credentials".into(),
            token: None,
        }),
    ))
}
