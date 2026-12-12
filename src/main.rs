use std::net::SocketAddr;

use tokio::sync::broadcast;
use tracing_subscriber::{layer::SubscriberExt, util::SubscriberInitExt, EnvFilter};
use web_chat::{
    build_app, init_db,
    state::{AppState, DEFAULT_MAX_USERS},
    BROADCAST_CHANNEL_SIZE,
};

#[tokio::main]
async fn main() {
    tracing_subscriber::registry()
        .with(EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()))
        .with(tracing_subscriber::fmt::layer())
        .init();

    dotenvy::dotenv().ok();

    let jwt_secret = std::env::var("JWT_SECRET")
        .expect("JWT_SECRET must be set in the environment or .env file");
    assert!(
        !jwt_secret.trim().is_empty(),
        "JWT_SECRET must not be empty"
    );

    let database_url = std::env::var("DATABASE_URL")
        .unwrap_or_else(|_| "sqlite://chat.db?mode=rwc".to_string());
    let port = std::env::var("PORT").unwrap_or_else(|_| "3000".to_string());
    let max_users = std::env::var("MAX_USERS")
        .ok()
        .and_then(|v| v.parse::<i64>().ok())
        .filter(|&n| n > 0)
        .unwrap_or(DEFAULT_MAX_USERS);

    let db = init_db(&database_url)
        .await
        .expect("Failed to initialize SQLite database");

    let (tx, _rx) = broadcast::channel(BROADCAST_CHANNEL_SIZE);
    let mut app_state = AppState::new(tx, db, jwt_secret);
    app_state.max_users = max_users;
    let app = build_app(app_state, true);

    let bind_addr = format!("0.0.0.0:{port}");
    tracing::info!(address = %bind_addr, max_users = max_users, "Server listening");

    let listener = tokio::net::TcpListener::bind(&bind_addr)
        .await
        .expect("Failed to bind TCP listener");

    axum::serve(
        listener,
        app.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .await
    .expect("Server exited with error");
}
