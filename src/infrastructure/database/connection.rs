//! Database Connection Management
//!
//! Manages SQLite database connections and initialization.

use rusqlite::{params, Connection, OptionalExtension};
use std::path::Path;
use std::sync::{Arc, Mutex};
use tracing::{debug, info};

/// Database connection wrapper.
///
/// We use `std::sync::Mutex` (not `tokio::sync::RwLock`) because
/// `rusqlite::Connection` is `Send` but not `Sync` (it contains internal
/// `RefCell`s). A `std::sync::Mutex<T>` is `Sync` whenever `T: Send`, so
/// `Arc<Mutex<Connection>>` is `Send + Sync`, which is what Tauri's
/// `State<...>` requires.
///
/// # Contention note — single `Mutex<Connection>` serializes all queries
///
/// Auralis intentionally keeps a single `rusqlite::Connection` behind one
/// `Mutex` rather than a connection pool (`r2d2`, `tokio-rusqlite`, etc.).
/// Adding a pool would pull in extra crates and require a schema migration
/// to handle concurrent writers — out of scope for this fix and forbidden by
/// the task constraints.
///
/// Serialization means every `SELECT`/`INSERT`/`UPDATE` holds the mutex for
/// its entire `prepare` + `execute` window. On desktop this is fine (low
/// concurrency: UI thread + scanner). On Android (phone) the scanner + playback +
/// sync can contend briefly, but this is a single-user device with low write
/// concurrency — a single `Mutex` is acceptable (see `try_connection()` for
/// non-blocking probe: background/opportunistic tasks should use
/// `try_connection()` and retry/backoff instead of blocking the async runtime).
///
/// Mitigations in place (no new deps):
/// - `PRAGMA journal_mode = WAL` — readers do not block writers and writers
///   do not block readers at the SQLite level; only the Rust mutex serializes.
/// - `PRAGMA synchronous = NORMAL` with WAL — safe and faster than `FULL`.
/// - `PRAGMA busy_timeout = 5000` — if SQLite itself would return
///   `SQLITE_BUSY` (e.g., two writers racing inside the same connection),
///   it busy-waits up to 5 s instead of failing immediately.
/// - Callers should keep the `MutexGuard` scope as short as possible and
///   never hold it across an `.await` (all repo methods do: they lock,
///   prepare, collect, then drop the guard before returning).
///
/// Future (no migration now): consider `tokio::task::spawn_blocking` around
/// every DB call to avoid blocking the async runtime while the mutex is
/// held, or a lightweight pool once the app needs true concurrent writes.
#[derive(Clone)]
pub struct Database {
    connection: Arc<Mutex<Connection>>,
}

impl Database {
    /// Create a new database connection
    pub fn new<P: AsRef<Path>>(path: P) -> Result<Self, DatabaseError> {
        let path = path.as_ref();
        info!(path = %path.display(), "Opening database");

        // Create parent directories if needed
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| DatabaseError::IoError(e.to_string()))?;
        }

        // Open connection
        let connection =
            Connection::open(path).map_err(|e| DatabaseError::ConnectionError(e.to_string()))?;

        // Enable foreign keys and WAL mode for better performance
        connection
            .execute_batch(
                "
                PRAGMA foreign_keys = ON;
                PRAGMA journal_mode = WAL;
                PRAGMA synchronous = NORMAL;
                PRAGMA busy_timeout = 5000;
                ",
            )
            .map_err(|e| DatabaseError::ConfigurationError(e.to_string()))?;

        info!("Database connection established");
        Ok(Self {
            connection: Arc::new(Mutex::new(connection)),
        })
    }

    /// Run database migrations
    pub fn run_migrations(&self) -> Result<(), DatabaseError> {
        debug!("Running database migrations");

        let connection = self
            .connection
            .lock()
            .map_err(|e| DatabaseError::ConnectionError(format!("Mutex poisoned: {e}")))?;

        // Create tables
        connection
            .execute_batch(
                r#"
                -- Tracks table
                CREATE TABLE IF NOT EXISTS tracks (
                    id TEXT PRIMARY KEY,
                    title TEXT NOT NULL,
                    artist TEXT,
                    album TEXT,
                    album_artist TEXT,
                    genre TEXT,
                    year INTEGER,
                    track_number INTEGER,
                    disc_number INTEGER,
                    duration_secs INTEGER NOT NULL DEFAULT 0,
                    file_path TEXT NOT NULL UNIQUE,
                    file_size INTEGER NOT NULL DEFAULT 0,
                    format TEXT NOT NULL DEFAULT 'mp3',
                    bitrate INTEGER,
                    sample_rate INTEGER,
                    album_art_path TEXT,
                    date_added TEXT NOT NULL,
                    last_played TEXT,
                    play_count INTEGER NOT NULL DEFAULT 0,
                    is_downloaded INTEGER NOT NULL DEFAULT 0,
                    source_url TEXT,
                    is_favorite INTEGER NOT NULL DEFAULT 0,
                    mtime INTEGER NOT NULL DEFAULT 0
                );

                -- Playlists table
                CREATE TABLE IF NOT EXISTS playlists (
                    id TEXT PRIMARY KEY,
                    name TEXT NOT NULL,
                    description TEXT,
                    created_at TEXT NOT NULL,
                    updated_at TEXT NOT NULL,
                    is_smart INTEGER NOT NULL DEFAULT 0,
                    track_ids TEXT NOT NULL DEFAULT '[]',
                    smart_criteria TEXT
                );

                -- Playlist tracks junction table
                CREATE TABLE IF NOT EXISTS playlist_tracks (
                    playlist_id TEXT NOT NULL,
                    track_id TEXT NOT NULL,
                    position INTEGER NOT NULL,
                    PRIMARY KEY (playlist_id, track_id),
                    FOREIGN KEY (playlist_id) REFERENCES playlists(id) ON DELETE CASCADE,
                    FOREIGN KEY (track_id) REFERENCES tracks(id) ON DELETE CASCADE
                );

                -- Paired devices table
                CREATE TABLE IF NOT EXISTS paired_devices (
                    id TEXT PRIMARY KEY,
                    name TEXT NOT NULL,
                    device_type TEXT NOT NULL,
                    ip_address TEXT,
                    paired_at TEXT NOT NULL,
                    last_sync TEXT,
                    status TEXT NOT NULL DEFAULT 'disconnected',
                    library_version INTEGER NOT NULL DEFAULT 0,
                    peer_id TEXT
                );

                -- Sync changes table
                CREATE TABLE IF NOT EXISTS sync_changes (
                    id TEXT PRIMARY KEY,
                    change_type TEXT NOT NULL,
                    entity_type TEXT NOT NULL,
                    entity_id TEXT NOT NULL,
                    payload TEXT NOT NULL,
                    timestamp TEXT NOT NULL,
                    applied INTEGER NOT NULL DEFAULT 0
                );

                -- Settings table (single row)
                CREATE TABLE IF NOT EXISTS settings (
                    id INTEGER PRIMARY KEY CHECK (id = 1),
                    data TEXT NOT NULL
                );

                -- Node identity table (single row: id = 1)
                CREATE TABLE IF NOT EXISTS node_identity (
                    id INTEGER PRIMARY KEY CHECK (id = 1),
                    secret_key BLOB NOT NULL,
                    node_id TEXT NOT NULL
                );

                -- YouTube PO-token cache table (QuickJS-ng resolver + on-demand WebView harvester)
                CREATE TABLE IF NOT EXISTS youtube_po_tokens (
                    cache_key TEXT PRIMARY KEY,
                    po_token TEXT NOT NULL,
                    visitor_data TEXT NOT NULL,
                    client_name TEXT NOT NULL,
                    minted_at INTEGER NOT NULL,
                    expires_at INTEGER NOT NULL
                );

                -- Indexes for performance
                CREATE INDEX IF NOT EXISTS idx_tracks_artist ON tracks(artist);
                CREATE INDEX IF NOT EXISTS idx_tracks_album ON tracks(album);
                CREATE INDEX IF NOT EXISTS idx_tracks_date_added ON tracks(date_added);
                CREATE INDEX IF NOT EXISTS idx_tracks_play_count ON tracks(play_count);
                CREATE INDEX IF NOT EXISTS idx_tracks_title ON tracks(title);
                CREATE INDEX IF NOT EXISTS idx_tracks_last_played ON tracks(last_played);
                CREATE INDEX IF NOT EXISTS idx_playlist_tracks_position ON playlist_tracks(playlist_id, position);
                CREATE INDEX IF NOT EXISTS idx_sync_changes_applied ON sync_changes(applied);
                CREATE INDEX IF NOT EXISTS idx_youtube_po_tokens_expires_at ON youtube_po_tokens(expires_at);
                "#,
            )
            .map_err(|e| DatabaseError::MigrationError(e.to_string()))?;

        debug!("Database migrations completed");
        // Ensure is_favorite column exists in case database was already created
        let _ = connection.execute(
            "ALTER TABLE tracks ADD COLUMN is_favorite INTEGER NOT NULL DEFAULT 0",
            [],
        );
        // Ensure mtime column exists in case database was already created
        let _ = connection.execute(
            "ALTER TABLE tracks ADD COLUMN mtime INTEGER NOT NULL DEFAULT 0",
            [],
        );
        // Ensure peer_id column exists for device alias persistence (HIGH deficiency fix)
        let _ = connection.execute("ALTER TABLE paired_devices ADD COLUMN peer_id TEXT", []);
        // Ensure node_identity table exists in case database was already created
        let _ = connection.execute(
            "CREATE TABLE IF NOT EXISTS node_identity (
                id INTEGER PRIMARY KEY CHECK (id = 1),
                secret_key BLOB NOT NULL,
                node_id TEXT NOT NULL
            )",
            [],
        );
        Ok(())
    }

    /// Retrieve the persistent Iroh node secret key, or generate and store one if it does not exist.
    ///
    /// This guarantees the node's `NodeId` never drifts on app restart.
    pub fn get_or_create_node_secret_key(&self) -> Result<iroh::SecretKey, DatabaseError> {
        let conn = self
            .connection
            .lock()
            .map_err(|e| DatabaseError::ConnectionError(format!("Mutex poisoned: {e}")))?;

        let mut stmt = conn
            .prepare("SELECT secret_key FROM node_identity WHERE id = 1")
            .map_err(|e| {
                DatabaseError::QueryError(format!("Failed to prepare node_identity query: {e}"))
            })?;

        let existing_key: Option<Vec<u8>> = stmt
            .query_row([], |row| row.get(0))
            .optional()
            .map_err(|e| {
                DatabaseError::QueryError(format!("Failed to query node_identity: {e}"))
            })?;

        if let Some(bytes) = existing_key {
            let key_array: [u8; 32] = bytes.try_into().map_err(|_| {
                DatabaseError::QueryError(
                    "Invalid secret_key length in node_identity (expected 32 bytes)".to_string(),
                )
            })?;
            return Ok(iroh::SecretKey::from_bytes(&key_array));
        }

        // Generate a new key and persist it
        let secret_key = iroh::SecretKey::generate();
        let secret_bytes = secret_key.to_bytes();
        let node_id = secret_key.public().to_string();

        conn.execute(
            "INSERT INTO node_identity (id, secret_key, node_id) VALUES (1, ?1, ?2)",
            params![&secret_bytes[..], &node_id],
        )
        .map_err(|e| DatabaseError::QueryError(format!("Failed to persist node_identity: {e}")))?;

        info!(node_id = %node_id, "Generated and stored persistent Iroh node identity");
        Ok(secret_key)
    }

    /// Get a guard for the connection. Note: blocks the current thread.
    ///
    /// Keep the guard scope minimal and never hold it across an `.await`.
    pub fn connection(&self) -> Result<std::sync::MutexGuard<'_, Connection>, DatabaseError> {
        self.connection
            .lock()
            .map_err(|e| DatabaseError::ConnectionError(format!("Mutex poisoned: {e}")))
    }

    /// Return a cloned handle to the shared SQLite connection mutex.
    pub fn shared_connection(&self) -> Arc<Mutex<Connection>> {
        Arc::clone(&self.connection)
    }

    /// Non-blocking attempt to acquire the connection.
    ///
    /// Returns `None` if the mutex is currently contended — caller can
    /// back off, log a `tracing::warn!`, and retry, rather than blocking
    /// the async runtime. This is the `try_lock` pattern mentioned in the
    /// task: it does not require a pool and is only used for opportunistic
    /// background work (scanners should still use `connection()` to guarantee
    /// progress). Unused by default; exposed for future callers.
    pub fn try_connection(&self) -> Option<std::sync::MutexGuard<'_, Connection>> {
        match self.connection.try_lock() {
            Ok(g) => Some(g),
            Err(_) => {
                tracing::warn!(
                    "Database mutex contended; caller should retry or use blocking lock"
                );
                None
            }
        }
    }
}

/// Database-related errors
#[derive(Debug, thiserror::Error)]
#[allow(clippy::enum_variant_names)]
pub enum DatabaseError {
    #[error("Connection error: {0}")]
    ConnectionError(String),

    #[error("Migration error: {0}")]
    MigrationError(String),

    #[error("Configuration error: {0}")]
    ConfigurationError(String),

    #[error("Query error: {0}")]
    QueryError(String),

    #[error("IO error: {0}")]
    IoError(String),
}

#[cfg(test)]
mod tests {
    use super::*;
    use uuid::Uuid;

    #[test]
    fn test_node_identity_persistence_and_retrieval() {
        let db_path =
            std::env::temp_dir().join(format!("test_auralis_node_id_{}.db", Uuid::new_v4()));
        let db = Database::new(&db_path).expect("failed to create database");
        db.run_migrations().expect("failed to run migrations");

        // First call: generates and stores new key
        let key1 = db
            .get_or_create_node_secret_key()
            .expect("first key generation failed");
        let node_id1 = key1.public().to_string();
        assert!(!node_id1.is_empty());

        // Second call: retrieves existing key
        let key2 = db
            .get_or_create_node_secret_key()
            .expect("second key retrieval failed");
        assert_eq!(key1.to_bytes(), key2.to_bytes());
        assert_eq!(node_id1, key2.public().to_string());

        // Close and reopen database: verifies persistence across restarts
        drop(db);
        let reopened_db = Database::new(&db_path).expect("failed to reopen database");
        reopened_db
            .run_migrations()
            .expect("failed to run migrations on reopen");
        let key3 = reopened_db
            .get_or_create_node_secret_key()
            .expect("third key retrieval failed");

        assert_eq!(key1.to_bytes(), key3.to_bytes());
        assert_eq!(node_id1, key3.public().to_string());

        let _ = std::fs::remove_file(&db_path);
    }

    #[test]
    fn test_node_identity_table_single_row_constraint() {
        let db_path = std::env::temp_dir().join(format!(
            "test_auralis_node_id_constraint_{}.db",
            Uuid::new_v4()
        ));
        let db = Database::new(&db_path).expect("failed to create database");
        db.run_migrations().expect("failed to run migrations");

        let _ = db
            .get_or_create_node_secret_key()
            .expect("key generation failed");

        // Attempting to insert a row with id != 1 must violate CHECK constraint
        let conn = db.connection().expect("connection guard failed");
        let result = conn.execute(
            "INSERT INTO node_identity (id, secret_key, node_id) VALUES (2, X'00', 'invalid')",
            [],
        );
        assert!(
            result.is_err(),
            "CHECK (id = 1) constraint must reject id = 2"
        );

        let _ = std::fs::remove_file(&db_path);
    }

    #[test]
    fn test_node_identity_corrupted_secret_key_length() {
        let db_path = std::env::temp_dir().join(format!(
            "test_auralis_node_id_corrupt_{}.db",
            Uuid::new_v4()
        ));
        let db = Database::new(&db_path).expect("failed to create database");
        db.run_migrations().expect("failed to run migrations");

        // Insert corrupt secret key (< 32 bytes)
        {
            let conn = db.connection().expect("connection guard failed");
            conn.execute(
                "INSERT INTO node_identity (id, secret_key, node_id) VALUES (1, X'1234', 'short')",
                [],
            )
            .expect("failed to insert corrupt key");
        }

        let result = db.get_or_create_node_secret_key();
        assert!(result.is_err(), "Must error on invalid key length");

        let _ = std::fs::remove_file(&db_path);
    }
}
