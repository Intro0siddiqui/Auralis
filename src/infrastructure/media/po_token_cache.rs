//! SQLite-backed YouTube Proof-of-Origin (PO) Token Cache
//!
//! Stores harvested `(po_token, visitor_data)` pairs in Auralis's existing
//! SQLite database (`auralis.db`) using `rusqlite` behind the same
//! `Arc<Mutex<Connection>>` pattern as [`crate::infrastructure::database::Database`].
//!
//! Default TTL is 8 hours (`DEFAULT_TTL_SECS`), clamped to the 6–12 hour window
//! (`MIN_TTL_SECS..=MAX_TTL_SECS`).

use crate::infrastructure::database::{Database, DatabaseError};
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};
use tracing::{debug, info};

/// Minimum allowed PO-token cache TTL (6 hours).
pub const MIN_TTL_SECS: i64 = 6 * 3600;

/// Default PO-token cache TTL (8 hours).
pub const DEFAULT_TTL_SECS: i64 = 8 * 3600;

/// Maximum allowed PO-token cache TTL (12 hours).
pub const MAX_TTL_SECS: i64 = 12 * 3600;

/// Clamp a caller-supplied TTL into the valid 6–12 hour window.
pub fn clamp_ttl_secs(ttl_secs: i64) -> i64 {
    ttl_secs.clamp(MIN_TTL_SECS, MAX_TTL_SECS)
}

/// Current Unix timestamp in seconds.
pub fn now_unix_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// A persisted PO-token entry returned by [`PoTokenCache`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CachedPoToken {
    pub cache_key: String,
    pub po_token: String,
    pub visitor_data: String,
    pub client_name: String,
    pub minted_at: i64,
    pub expires_at: i64,
}

impl CachedPoToken {
    /// Returns `true` if this entry is expired at `now_secs`.
    pub fn is_expired_at(&self, now_secs: i64) -> bool {
        now_secs >= self.expires_at
    }
}

/// Errors produced by [`PoTokenCache`].
#[derive(Debug, thiserror::Error)]
pub enum PoTokenCacheError {
    #[error("Database error: {0}")]
    Database(String),

    #[error("Invalid cache entry: {0}")]
    InvalidInput(String),
}

impl From<DatabaseError> for PoTokenCacheError {
    fn from(err: DatabaseError) -> Self {
        Self::Database(err.to_string())
    }
}

impl From<rusqlite::Error> for PoTokenCacheError {
    fn from(err: rusqlite::Error) -> Self {
        Self::Database(err.to_string())
    }
}

/// SQLite-backed cache for YouTube PO tokens and visitor data.
///
/// Cheap to clone (`Arc<Mutex<Connection>>`) and `Send + Sync` so it can be
/// stored in Tauri managed state (`app.manage(cache)`).
#[derive(Clone)]
pub struct PoTokenCache {
    connection: Arc<Mutex<Connection>>,
}

impl PoTokenCache {
    /// Share the underlying connection mutex of an existing [`Database`].
    pub fn from_database(db: &Database) -> Result<Self, PoTokenCacheError> {
        let cache = Self {
            connection: db.shared_connection(),
        };
        cache.init_schema()?;
        Ok(cache)
    }

    /// Wrap an existing shared `rusqlite::Connection` mutex.
    pub fn from_shared_connection(
        connection: Arc<Mutex<Connection>>,
    ) -> Result<Self, PoTokenCacheError> {
        let cache = Self { connection };
        cache.init_schema()?;
        Ok(cache)
    }

    /// Open a standalone file-backed PO-token cache database.
    pub fn open<P: AsRef<Path>>(path: P) -> Result<Self, PoTokenCacheError> {
        let path = path.as_ref();
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)
                    .map_err(|e| PoTokenCacheError::Database(format!("IO error: {e}")))?;
            }
        }
        let conn = Connection::open(path)?;
        conn.execute_batch(
            "
            PRAGMA journal_mode = WAL;
            PRAGMA synchronous = NORMAL;
            PRAGMA busy_timeout = 5000;
            ",
        )?;
        let cache = Self {
            connection: Arc::new(Mutex::new(conn)),
        };
        cache.init_schema()?;
        Ok(cache)
    }

    /// Create an isolated in-memory PO-token cache (useful for unit tests).
    pub fn in_memory() -> Result<Self, PoTokenCacheError> {
        let conn = Connection::open_in_memory()?;
        let cache = Self {
            connection: Arc::new(Mutex::new(conn)),
        };
        cache.init_schema()?;
        Ok(cache)
    }

    /// Build a normalized cache key scoped to client and target identifier
    /// (for example `"WEB:jNQXAC9IVRw"` or `"WEB:global"`).
    pub fn build_cache_key(client_name: &str, scope: &str) -> String {
        let client = client_name.trim().to_ascii_uppercase();
        let client = if client.is_empty() {
            "WEB"
        } else {
            client.as_str()
        };
        let scope = scope.trim();
        let scope = if scope.is_empty() { "global" } else { scope };
        format!("{client}:{scope}")
    }

    /// Ensure the `youtube_po_tokens` table and expiration index exist.
    pub fn init_schema(&self) -> Result<(), PoTokenCacheError> {
        let conn = self
            .connection
            .lock()
            .map_err(|e| PoTokenCacheError::Database(format!("Mutex poisoned: {e}")))?;
        conn.execute_batch(
            r#"
            CREATE TABLE IF NOT EXISTS youtube_po_tokens (
                cache_key TEXT PRIMARY KEY,
                po_token TEXT NOT NULL,
                visitor_data TEXT NOT NULL,
                client_name TEXT NOT NULL,
                minted_at INTEGER NOT NULL,
                expires_at INTEGER NOT NULL
            );
            CREATE INDEX IF NOT EXISTS idx_youtube_po_tokens_expires_at
                ON youtube_po_tokens(expires_at);
            "#,
        )?;
        Ok(())
    }

    /// Fetch a non-expired cached PO token using the current system clock.
    ///
    /// Automatically removes the row if it exists but is expired.
    pub fn get_valid(&self, cache_key: &str) -> Result<Option<CachedPoToken>, PoTokenCacheError> {
        self.get_valid_at(cache_key, now_unix_secs())
    }

    /// Fetch a non-expired cached PO token evaluated at `now_secs`.
    ///
    /// If a row exists with `expires_at <= now_secs`, it is treated as a miss
    /// and deleted automatically so stale tokens do not linger.
    pub fn get_valid_at(
        &self,
        cache_key: &str,
        now_secs: i64,
    ) -> Result<Option<CachedPoToken>, PoTokenCacheError> {
        let key = cache_key.trim();
        if key.is_empty() {
            return Err(PoTokenCacheError::InvalidInput(
                "cache_key must not be empty".to_string(),
            ));
        }

        let conn = self
            .connection
            .lock()
            .map_err(|e| PoTokenCacheError::Database(format!("Mutex poisoned: {e}")))?;

        let row: Option<CachedPoToken> = conn
            .query_row(
                "SELECT cache_key, po_token, visitor_data, client_name, minted_at, expires_at
                 FROM youtube_po_tokens
                 WHERE cache_key = ?1",
                params![key],
                |r| {
                    Ok(CachedPoToken {
                        cache_key: r.get(0)?,
                        po_token: r.get(1)?,
                        visitor_data: r.get(2)?,
                        client_name: r.get(3)?,
                        minted_at: r.get(4)?,
                        expires_at: r.get(5)?,
                    })
                },
            )
            .optional()?;

        match row {
            Some(entry) if !entry.is_expired_at(now_secs) => {
                debug!(
                    cache_key = %entry.cache_key,
                    client_name = %entry.client_name,
                    ttl_remaining_secs = entry.expires_at - now_secs,
                    "PO-token cache hit"
                );
                Ok(Some(entry))
            }
            Some(expired) => {
                debug!(
                    cache_key = %expired.cache_key,
                    expired_at = expired.expires_at,
                    now_secs,
                    "PO-token cache entry expired; deleting"
                );
                let _ = conn.execute(
                    "DELETE FROM youtube_po_tokens WHERE cache_key = ?1",
                    params![key],
                );
                Ok(None)
            }
            None => Ok(None),
        }
    }

    /// Insert or overwrite a PO-token entry using the current system clock.
    ///
    /// `ttl_secs` defaults to [`DEFAULT_TTL_SECS`] (8 hours) and is clamped to
    /// `[MIN_TTL_SECS, MAX_TTL_SECS]` (6–12 hours).
    pub fn upsert(
        &self,
        cache_key: &str,
        po_token: &str,
        visitor_data: &str,
        client_name: &str,
        ttl_secs: Option<i64>,
    ) -> Result<CachedPoToken, PoTokenCacheError> {
        self.upsert_at(
            cache_key,
            po_token,
            visitor_data,
            client_name,
            now_unix_secs(),
            ttl_secs,
        )
    }

    /// Insert or overwrite a PO-token entry with an explicit `minted_at` timestamp.
    pub fn upsert_at(
        &self,
        cache_key: &str,
        po_token: &str,
        visitor_data: &str,
        client_name: &str,
        minted_at: i64,
        ttl_secs: Option<i64>,
    ) -> Result<CachedPoToken, PoTokenCacheError> {
        let key = cache_key.trim();
        let token = po_token.trim();
        let client = client_name.trim();
        if key.is_empty() {
            return Err(PoTokenCacheError::InvalidInput(
                "cache_key must not be empty".to_string(),
            ));
        }
        if token.is_empty() {
            return Err(PoTokenCacheError::InvalidInput(
                "po_token must not be empty".to_string(),
            ));
        }
        let client = if client.is_empty() { "WEB" } else { client };
        let effective_ttl = clamp_ttl_secs(ttl_secs.unwrap_or(DEFAULT_TTL_SECS));
        let expires_at = minted_at.saturating_add(effective_ttl);
        let visitor = visitor_data.trim();

        let conn = self
            .connection
            .lock()
            .map_err(|e| PoTokenCacheError::Database(format!("Mutex poisoned: {e}")))?;

        conn.execute(
            "INSERT INTO youtube_po_tokens
                (cache_key, po_token, visitor_data, client_name, minted_at, expires_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT(cache_key) DO UPDATE SET
                po_token = excluded.po_token,
                visitor_data = excluded.visitor_data,
                client_name = excluded.client_name,
                minted_at = excluded.minted_at,
                expires_at = excluded.expires_at",
            params![key, token, visitor, client, minted_at, expires_at],
        )?;

        info!(
            cache_key = %key,
            client_name = %client,
            token_len = token.len(),
            ttl_secs = effective_ttl,
            "Persisted PO token in SQLite cache"
        );

        Ok(CachedPoToken {
            cache_key: key.to_string(),
            po_token: token.to_string(),
            visitor_data: visitor.to_string(),
            client_name: client.to_string(),
            minted_at,
            expires_at,
        })
    }

    /// Delete a specific cached entry by `cache_key`.
    ///
    /// Returns `true` if a row was removed.
    pub fn invalidate(&self, cache_key: &str) -> Result<bool, PoTokenCacheError> {
        let key = cache_key.trim();
        if key.is_empty() {
            return Err(PoTokenCacheError::InvalidInput(
                "cache_key must not be empty".to_string(),
            ));
        }

        let conn = self
            .connection
            .lock()
            .map_err(|e| PoTokenCacheError::Database(format!("Mutex poisoned: {e}")))?;

        let deleted = conn.execute(
            "DELETE FROM youtube_po_tokens WHERE cache_key = ?1",
            params![key],
        )?;

        if deleted > 0 {
            debug!(cache_key = %key, "Invalidated cached PO token");
        }
        Ok(deleted > 0)
    }

    /// Delete all expired rows using the current system clock.
    pub fn prune_expired(&self) -> Result<usize, PoTokenCacheError> {
        self.prune_expired_at(now_unix_secs())
    }

    /// Delete all rows where `expires_at <= now_secs`.
    pub fn prune_expired_at(&self, now_secs: i64) -> Result<usize, PoTokenCacheError> {
        let conn = self
            .connection
            .lock()
            .map_err(|e| PoTokenCacheError::Database(format!("Mutex poisoned: {e}")))?;

        let deleted = conn.execute(
            "DELETE FROM youtube_po_tokens WHERE expires_at <= ?1",
            params![now_secs],
        )?;

        if deleted > 0 {
            info!(deleted, "Pruned expired PO tokens from SQLite cache");
        }
        Ok(deleted)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn insert_and_cache_hit() {
        let cache = PoTokenCache::in_memory().expect("in-memory cache");
        let t0 = 1_700_000_000;

        let saved = cache
            .upsert_at("WEB:abc123", "pot_value_1", "visitor_1", "WEB", t0, None)
            .expect("upsert");

        assert_eq!(saved.cache_key, "WEB:abc123");
        assert_eq!(saved.po_token, "pot_value_1");
        assert_eq!(saved.visitor_data, "visitor_1");
        assert_eq!(saved.client_name, "WEB");
        assert_eq!(saved.minted_at, t0);
        assert_eq!(saved.expires_at, t0 + DEFAULT_TTL_SECS);

        let hit = cache
            .get_valid_at("WEB:abc123", t0 + 3600)
            .expect("get_valid_at")
            .expect("expected cache hit");
        assert_eq!(hit, saved);
    }

    #[test]
    fn expiry_miss_deletes_stale_row() {
        let cache = PoTokenCache::in_memory().expect("in-memory cache");
        let t0 = 1_700_000_000;

        cache
            .upsert_at(
                "WEB:expiring",
                "pot_old",
                "visitor_old",
                "WEB",
                t0,
                Some(MIN_TTL_SECS),
            )
            .expect("upsert");

        // Just before expiry -> hit
        assert!(cache
            .get_valid_at("WEB:expiring", t0 + MIN_TTL_SECS - 1)
            .expect("query")
            .is_some());

        // Exactly at expiry -> miss (and deleted)
        assert!(cache
            .get_valid_at("WEB:expiring", t0 + MIN_TTL_SECS)
            .expect("query")
            .is_none());

        // Even querying earlier now returns None because the stale row was deleted
        assert!(cache
            .get_valid_at("WEB:expiring", t0)
            .expect("query")
            .is_none());
    }

    #[test]
    fn invalidate_removes_only_target_key() {
        let cache = PoTokenCache::in_memory().expect("in-memory cache");
        let t0 = 1_700_000_000;

        cache
            .upsert_at("WEB:k1", "tok1", "vis1", "WEB", t0, None)
            .expect("upsert k1");
        cache
            .upsert_at("MWEB:k2", "tok2", "vis2", "MWEB", t0, None)
            .expect("upsert k2");

        assert!(cache.invalidate("WEB:k1").expect("invalidate k1"));
        assert!(!cache.invalidate("WEB:k1").expect("second invalidate k1"));

        assert!(cache.get_valid_at("WEB:k1", t0 + 10).expect("q1").is_none());
        assert!(cache
            .get_valid_at("MWEB:k2", t0 + 10)
            .expect("q2")
            .is_some());
    }

    #[test]
    fn overwrite_updates_existing_entry() {
        let cache = PoTokenCache::in_memory().expect("in-memory cache");
        let t0 = 1_700_000_000;

        cache
            .upsert_at(
                "WEB:shared",
                "tok_v1",
                "vis_v1",
                "WEB",
                t0,
                Some(MIN_TTL_SECS),
            )
            .expect("first upsert");
        let updated = cache
            .upsert_at(
                "WEB:shared",
                "tok_v2",
                "vis_v2",
                "MWEB",
                t0 + 1000,
                Some(MAX_TTL_SECS),
            )
            .expect("second upsert");

        assert_eq!(updated.po_token, "tok_v2");
        assert_eq!(updated.visitor_data, "vis_v2");
        assert_eq!(updated.client_name, "MWEB");
        assert_eq!(updated.minted_at, t0 + 1000);
        assert_eq!(updated.expires_at, t0 + 1000 + MAX_TTL_SECS);

        let hit = cache
            .get_valid_at("WEB:shared", t0 + 2000)
            .expect("query")
            .expect("expected updated hit");
        assert_eq!(hit, updated);
    }

    #[test]
    fn prune_expired_removes_only_expired_rows() {
        let cache = PoTokenCache::in_memory().expect("in-memory cache");
        let t0 = 1_700_000_000;

        cache
            .upsert_at("WEB:old1", "tok1", "vis1", "WEB", t0, Some(MIN_TTL_SECS))
            .expect("upsert old1");
        cache
            .upsert_at(
                "WEB:old2",
                "tok2",
                "vis2",
                "WEB",
                t0,
                Some(DEFAULT_TTL_SECS),
            )
            .expect("upsert old2");
        cache
            .upsert_at(
                "WEB:fresh",
                "tok3",
                "vis3",
                "WEB",
                t0 + 5 * 3600,
                Some(MAX_TTL_SECS),
            )
            .expect("upsert fresh");

        let pruned = cache
            .prune_expired_at(t0 + DEFAULT_TTL_SECS)
            .expect("prune");
        assert_eq!(pruned, 2);

        assert!(cache
            .get_valid_at("WEB:old1", t0)
            .expect("q old1")
            .is_none());
        assert!(cache
            .get_valid_at("WEB:old2", t0)
            .expect("q old2")
            .is_none());
        assert!(cache
            .get_valid_at("WEB:fresh", t0 + DEFAULT_TTL_SECS)
            .expect("q fresh")
            .is_some());
    }

    #[test]
    fn ttl_is_clamped_to_6_to_12_hours() {
        assert_eq!(clamp_ttl_secs(60), MIN_TTL_SECS);
        assert_eq!(clamp_ttl_secs(MIN_TTL_SECS), MIN_TTL_SECS);
        assert_eq!(clamp_ttl_secs(DEFAULT_TTL_SECS), DEFAULT_TTL_SECS);
        assert_eq!(clamp_ttl_secs(MAX_TTL_SECS), MAX_TTL_SECS);
        assert_eq!(clamp_ttl_secs(48 * 3600), MAX_TTL_SECS);
    }

    #[test]
    fn rejects_empty_key_or_token() {
        let cache = PoTokenCache::in_memory().expect("in-memory cache");
        assert!(cache.get_valid_at("", 0).is_err());
        assert!(cache.invalidate("   ").is_err());
        assert!(cache.upsert_at("", "tok", "vis", "WEB", 0, None).is_err());
        assert!(cache
            .upsert_at("WEB:k", "   ", "vis", "WEB", 0, None)
            .is_err());
    }
}
