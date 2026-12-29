//! Tauri-free PO-token cache, harvester and attestation service.
//!
//! Wraps [`PoTokenCache`] and [`PoTokenHarvester`] behind a small service type
//! that can be used by the native application shell as well as by legacy
//! command handlers. No desktop UI runtime types are referenced here.

use crate::infrastructure::media::po_token_cache::{CachedPoToken, PoTokenCache};
use crate::infrastructure::media::po_token_harvester::{
    HarvestedPoToken, HarvesterAppContext, PoTokenHarvester,
};
use crate::infrastructure::media::qjs_resolver;
use tracing::warn;

/// Default InnerTube client name used when none is supplied.
pub const DEFAULT_CLIENT_NAME: &str = "WEB";

/// Build the global PO-token cache key for `client_name`.
pub fn cache_key_for_client(client_name: &str) -> String {
    PoTokenCache::build_cache_key(client_name, "global")
}

/// Return a valid cached PO token for `client_name`, if one exists.
pub fn cached_token(
    cache: &PoTokenCache,
    client_name: &str,
) -> Result<Option<CachedPoToken>, String> {
    let key = cache_key_for_client(client_name);
    cache.get_valid(&key).map_err(|e| e.to_string())
}

/// Remove injected PO-token fields from resolver options before a retry.
pub fn clear_injected_token_opts(opts: &mut serde_json::Value) {
    if let Some(map) = opts.as_object_mut() {
        map.remove("poToken");
        map.remove("po_token");
        map.remove("visitorData");
        map.remove("visitor_data");
    }
}

/// PO-token/attestation facade backed by a SQLite cache and harvester.
#[derive(Clone)]
pub struct PoTokenService {
    harvester: PoTokenHarvester,
}

impl PoTokenService {
    /// Create a service from an existing cache.
    pub fn new(cache: PoTokenCache) -> Self {
        Self {
            harvester: PoTokenHarvester::new(cache),
        }
    }

    /// Wrap an already constructed harvester.
    pub fn from_harvester(harvester: PoTokenHarvester) -> Self {
        Self { harvester }
    }

    /// Access the underlying harvester.
    pub fn harvester(&self) -> &PoTokenHarvester {
        &self.harvester
    }

    /// Access the underlying SQLite token cache.
    pub fn cache(&self) -> &PoTokenCache {
        self.harvester.cache()
    }

    /// Return a valid cached token for `client_name`, bypassing the harvester.
    pub fn cached(&self, client_name: &str) -> Result<Option<CachedPoToken>, String> {
        cached_token(self.cache(), client_name)
    }

    /// Deliver a token harvested by an external UI/bridge hook to a waiting
    /// harvest request. Returns `Ok(true)` when a waiter consumed it.
    pub fn record_harvested_token(&self, payload: HarvestedPoToken) -> Result<bool, String> {
        self.harvester.submit_harvested(payload)
    }

    /// Persist a token harvested directly through a [`DownloadWebViewHost`]
    /// into the SQLite PO-token cache for `client_name`.
    pub fn cache_harvested_token(
        &self,
        payload: &HarvestedPoToken,
        client_name: &str,
    ) -> Result<CachedPoToken, String> {
        let cache_key = cache_key_for_client(client_name);
        self.harvester
            .cache()
            .upsert(
                &cache_key,
                &payload.po_token,
                payload.visitor_data.as_deref().unwrap_or(""),
                client_name,
                None,
            )
            .map_err(|e| format!("Failed to cache harvested PO token: {e}"))
    }

    /// Signal a harvest failure to a waiting request.
    pub fn fail_harvest(&self, video_id: &str, error: &str) -> Result<bool, String> {
        self.harvester.fail_harvest(video_id, error)
    }

    /// Fetch a cached token or start a harvester request for `video_id`.
    ///
    /// The `ctx` argument is the infrastructure harvest context (unit on
    /// builds without the legacy desktop shell, the shell's app handle when
    /// that feature is enabled). This module never names a UI runtime type.
    pub async fn harvest_token(
        &self,
        ctx: &HarvesterAppContext,
        video_id: &str,
        client_name: Option<&str>,
        force_refresh: bool,
    ) -> Result<HarvestedPoToken, String> {
        let client = client_name.unwrap_or(DEFAULT_CLIENT_NAME);
        let cache_key = cache_key_for_client(client);
        let cached = self
            .harvester
            .get_or_harvest(ctx, video_id, client, &cache_key, force_refresh)
            .await?;

        Ok(HarvestedPoToken {
            video_id: video_id.to_string(),
            po_token: cached.po_token,
            visitor_data: (!cached.visitor_data.is_empty()).then_some(cached.visitor_data),
            source: "sqlite_cache_or_webview_harvest".to_string(),
        })
    }

    /// Attach a cached or freshly harvested PO token to resolver options when
    /// a video id can be extracted from `url`.
    pub async fn attach_to_opts(
        &self,
        ctx: &HarvesterAppContext,
        url: &str,
        opts: &mut serde_json::Value,
        force_refresh: bool,
    ) {
        let Some(video_id) = qjs_resolver::extract_youtube_video_id(url) else {
            return;
        };
        let client_name = opts
            .get("client")
            .and_then(|v| v.as_str())
            .unwrap_or(DEFAULT_CLIENT_NAME);
        let cache_key = cache_key_for_client(client_name);

        match self
            .harvester
            .get_or_harvest(ctx, &video_id, client_name, &cache_key, force_refresh)
            .await
        {
            Ok(token) => {
                qjs_resolver::inject_po_token_opts(opts, &token.po_token, &token.visitor_data);
            }
            Err(e) => {
                warn!(
                    video_id = %video_id,
                    error = %e,
                    "PO-token harvest unavailable; proceeding without injected token"
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cache_key_is_stable_and_client_scoped() {
        assert_eq!(cache_key_for_client("WEB"), cache_key_for_client("WEB"));
        assert_ne!(cache_key_for_client("WEB"), cache_key_for_client("ANDROID"));
    }

    #[test]
    fn clear_injected_token_only_removes_token_fields() {
        let mut opts = serde_json::json!({
            "client": "WEB",
            "poToken": "abc",
            "po_token": "abc",
            "visitorData": "vd",
            "visitor_data": "vd",
            "container": "m4a"
        });
        clear_injected_token_opts(&mut opts);
        let map = opts.as_object().unwrap();
        assert!(!map.contains_key("poToken"));
        assert!(!map.contains_key("po_token"));
        assert!(!map.contains_key("visitorData"));
        assert!(!map.contains_key("visitor_data"));
        assert_eq!(map.get("client").and_then(|v| v.as_str()), Some("WEB"));
        assert_eq!(map.get("container").and_then(|v| v.as_str()), Some("m4a"));
    }

    #[test]
    fn cached_lookup_returns_sqlite_entry() {
        let cache = PoTokenCache::in_memory().expect("in-memory cache");
        let key = cache_key_for_client("WEB");
        let stored = cache
            .upsert(&key, "token-123", "visitor-456", "WEB", Some(3600))
            .expect("upsert");
        let hit = cached_token(&cache, "WEB")
            .expect("cached lookup")
            .expect("entry present");
        assert_eq!(hit.po_token, "token-123");
        assert_eq!(hit.visitor_data, "visitor-456");
        assert_eq!(hit, stored);
        assert!(cached_token(&cache, "ANDROID").unwrap().is_none());
    }

    #[test]
    fn record_harvested_without_waiter_returns_false() {
        let cache = PoTokenCache::in_memory().expect("in-memory cache");
        let service = PoTokenService::new(cache);
        let delivered = service
            .record_harvested_token(HarvestedPoToken {
                video_id: "abc123".to_string(),
                po_token: "pot".to_string(),
                visitor_data: Some("vd".to_string()),
                source: "test".to_string(),
            })
            .expect("record token");
        assert!(!delivered);
    }

    #[test]
    fn service_exposes_its_cache() {
        let cache = PoTokenCache::in_memory().expect("in-memory cache");
        let key = cache_key_for_client("WEB");
        cache
            .upsert(&key, "cached-pot", "cached-visitor", "WEB", Some(3600))
            .expect("upsert");
        let service = PoTokenService::new(cache);
        let hit = service.cached("WEB").unwrap().unwrap();
        assert_eq!(hit.po_token, "cached-pot");
        assert_eq!(hit.visitor_data, "cached-visitor");
    }

    #[test]
    fn cache_harvested_token_persists_to_sqlite_cache() {
        let cache = PoTokenCache::in_memory().expect("in-memory cache");
        let service = PoTokenService::new(cache);
        let token = HarvestedPoToken {
            video_id: "abc123".to_string(),
            po_token: "pot-direct".to_string(),
            visitor_data: Some("visitor-direct".to_string()),
            source: "webview_host".to_string(),
        };
        let cached = service
            .cache_harvested_token(&token, DEFAULT_CLIENT_NAME)
            .expect("cache token");
        assert_eq!(cached.po_token, "pot-direct");
        assert_eq!(cached.visitor_data, "visitor-direct");
        assert_eq!(
            service
                .cached(DEFAULT_CLIENT_NAME)
                .unwrap()
                .unwrap()
                .po_token,
            "pot-direct"
        );
    }
}
