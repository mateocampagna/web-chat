use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use sqlx::{Pool, Sqlite};
use tokio::sync::broadcast;

pub const DEFAULT_MAX_USERS: i64 = 1_000;
pub const DEFAULT_HISTORY_LIMIT: i64 = 500;
pub const DEFAULT_DB_RETENTION_LIMIT: i64 = 10_000;

#[derive(Clone)]
pub struct AppState {
    pub tx: broadcast::Sender<String>,
    pub db: Pool<Sqlite>,
    pub jwt_secret: String,
    pub online_users: Arc<Mutex<HashMap<String, usize>>>,
    pub max_users: i64,
    pub history_limit: i64,
    pub db_retention_limit: i64,
    pub ws_rate_limit: bool,
}

impl AppState {
    pub fn new(tx: broadcast::Sender<String>, db: Pool<Sqlite>, jwt_secret: String) -> Self {
        Self {
            tx,
            db,
            jwt_secret,
            online_users: Arc::new(Mutex::new(HashMap::new())),
            max_users: DEFAULT_MAX_USERS,
            history_limit: DEFAULT_HISTORY_LIMIT,
            db_retention_limit: DEFAULT_DB_RETENTION_LIMIT,
            ws_rate_limit: true,
        }
    }

    /// Registers a newly connected socket for `username` and returns the sorted list of online users.
    pub fn user_connected(&self, username: &str) -> Vec<String> {
        let mut guard = self.online_users.lock().unwrap_or_else(|e| e.into_inner());
        *guard.entry(username.to_string()).or_insert(0) += 1;
        Self::sorted_users(&guard)
    }

    /// Deregisters a disconnected socket for `username` and returns the sorted list of online users.
    pub fn user_disconnected(&self, username: &str) -> Vec<String> {
        let mut guard = self.online_users.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(count) = guard.get_mut(username) {
            if *count <= 1 {
                guard.remove(username);
            } else {
                *count -= 1;
            }
        }
        Self::sorted_users(&guard)
    }

    fn sorted_users(map: &HashMap<String, usize>) -> Vec<String> {
        let mut users: Vec<String> = map.keys().cloned().collect();
        users.sort();
        users
    }
}
