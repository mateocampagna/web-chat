pub mod handlers;
pub mod state;

use std::sync::Arc;
use std::time::Duration;

use axum::{
    routing::{any, get, post},
    Router,
};
use sqlx::{sqlite::SqlitePoolOptions, Pool, Sqlite};
use tower_governor::{governor::GovernorConfigBuilder, GovernorLayer};

use crate::state::AppState;

pub const BROADCAST_CHANNEL_SIZE: usize = 256;

/// Initializes the SQLite connection pool, enables WAL mode for concurrent reads/writes,
/// and ensures required tables exist.
pub async fn init_db(database_url: &str) -> Result<Pool<Sqlite>, sqlx::Error> {
    let db = SqlitePoolOptions::new()
        .max_connections(5)
        .connect(database_url)
        .await?;

    sqlx::query("PRAGMA journal_mode = WAL;").execute(&db).await.ok();
    sqlx::query("PRAGMA synchronous = NORMAL;").execute(&db).await.ok();
    sqlx::query("PRAGMA busy_timeout = 5000;").execute(&db).await.ok();

    sqlx::query(
        "CREATE TABLE IF NOT EXISTS messages (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            name TEXT NOT NULL,
            msg TEXT NOT NULL,
            color TEXT NOT NULL DEFAULT 'user-color-1',
            created_at DATETIME DEFAULT CURRENT_TIMESTAMP
        )",
    )
    .execute(&db)
    .await?;

    sqlx::query(
        "ALTER TABLE messages ADD COLUMN color TEXT NOT NULL DEFAULT 'user-color-1'",
    )
    .execute(&db)
    .await
    .ok();

    sqlx::query(
        "CREATE TABLE IF NOT EXISTS users (
            username TEXT PRIMARY KEY,
            password_hash TEXT NOT NULL
        )",
    )
    .execute(&db)
    .await?;

    Ok(db)
}

/// Builds the Axum router with all HTTP/WebSocket routes and optional per-IP rate limiting.
pub fn build_app(app_state: AppState, enable_rate_limit: bool) -> Router {
    let auth_routes = Router::new()
        .route("/register", post(handlers::register_handler))
        .route("/login", post(handlers::login_handler));

    let auth_routes = if enable_rate_limit {
        let governor_conf = Arc::new(
            GovernorConfigBuilder::default()
                .per_second(30)
                .burst_size(5)
                .finish()
                .expect("Invalid rate limiter configuration"),
        );

        let governor_limiter = governor_conf.limiter().clone();
        std::thread::spawn(move || loop {
            std::thread::sleep(Duration::from_secs(60));
            governor_limiter.retain_recent();
        });

        auth_routes.layer(GovernorLayer::new(governor_conf))
    } else {
        auth_routes
    };

    Router::new()
        .route("/health", get(handlers::health_handler))
        .route("/", get(handlers::html_handler))
        .route("/chat", get(handlers::chat_html_handler))
        .route("/style.css", get(handlers::css_handler))
        .route("/client.js", get(handlers::js_handler))
        .route("/ws", any(handlers::ws_handler))
        .merge(auth_routes)
        .with_state(app_state)
}
