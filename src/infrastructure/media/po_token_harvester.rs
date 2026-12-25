//! On-Demand OS WebView PO-Token Harvester
//!
//! Spawns a hidden, off-screen temporary Tauri `WebviewWindow` **only** on a
//! SQLite PO-token cache miss/expiry (or explicit force refresh / 403 retry),
//! intercepts the authentic YouTube watch-page PO token and `VISITOR_DATA`
//! emitted by YouTube's own BotGuard client, persists them into
//! [`PoTokenCache`], and unconditionally closes/destroys the WebView on every
//! exit path (success, error, timeout, or drop) so steady-state memory stays
//! zero-WebView.
//!
//! Uses a `tokio::sync::Mutex` single-flight guard so concurrent audio resolves
//! never spawn duplicate WebViews: waiters re-check SQLite immediately after
//! acquiring the lock.

use crate::infrastructure::media::po_token_cache::{
    clamp_ttl_secs, CachedPoToken, PoTokenCache, DEFAULT_TTL_SECS,
};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tauri::AppHandle;
use tokio::sync::{oneshot, Mutex as AsyncMutex};
use tracing::{debug, info};
#[cfg(desktop)]
use tracing::warn;

/// Default timeout for a single hidden WebView PO-token harvest.
pub const DEFAULT_HARVEST_TIMEOUT: Duration = Duration::from_secs(18);

/// Injection script run inside the temporary YouTube watch-page WebView.
///
/// Mirrors the existing hook in `src/commands/attestation.rs`: intercepts
/// `fetch` and `XMLHttpRequest.prototype.send` JSON payloads carrying
/// `serviceIntegrityDimensions.poToken`, reads `window.ytcfg.get('VISITOR_DATA')`,
/// and reports them back to Rust via the `record_harvested_po_token` command.
pub const PO_HARVEST_HOOK_SCRIPT: &str = r#"
    (() => {
        let reported = false;
        function notify(poToken, visitorData, vid) {
            if (reported || !poToken) return;
            try {
                const resolvedVid =
                    vid ||
                    new URLSearchParams(window.location.search).get('v') ||
                    '';
                const resolvedVisitor =
                    visitorData ||
                    (window.ytcfg && typeof window.ytcfg.get === 'function'
                        ? window.ytcfg.get('VISITOR_DATA')
                        : null);
                const payload = {
                    videoId: resolvedVid,
                    poToken: poToken,
                    visitorData: resolvedVisitor || null,
                    source: 'webview_harvest'
                };
                if (window.__TAURI_INTERNALS__ && window.__TAURI_INTERNALS__.invoke) {
                    reported = true;
                    window.__TAURI_INTERNALS__.invoke('record_harvested_po_token', { payload });
                }
            } catch (_) {}
        }

        const _origFetch = window.fetch;
        if (typeof _origFetch === 'function') {
            window.fetch = async function(...args) {
                const [, cfg] = args;
                if (cfg && typeof cfg.body === 'string') {
                    try {
                        const parsed = JSON.parse(cfg.body);
                        const pot = parsed?.serviceIntegrityDimensions?.poToken;
                        const vd = parsed?.context?.client?.visitorData || null;
                        if (pot) notify(pot, vd, parsed?.videoId);
                    } catch (_) {}
                }
                return _origFetch.apply(this, args);
            };
        }

        const _origSend = XMLHttpRequest.prototype.send;
        XMLHttpRequest.prototype.send = function(body) {
            if (typeof body === 'string') {
                try {
                    const parsed = JSON.parse(body);
                    const pot = parsed?.serviceIntegrityDimensions?.poToken;
                    const vd = parsed?.context?.client?.visitorData || null;
                    if (pot) notify(pot, vd, parsed?.videoId);
                } catch (_) {}
            }
            return _origSend.call(this, body);
        };
    })();
"#;

/// Payload received from the injected WebView hook via IPC.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HarvestedPoToken {
    #[serde(rename = "videoId", alias = "video_id")]
    pub video_id: String,
    #[serde(rename = "poToken", alias = "po_token")]
    pub po_token: String,
    #[serde(rename = "visitorData", alias = "visitor_data", default)]
    pub visitor_data: Option<String>,
    #[serde(default)]
    pub source: String,
}

/// Coordinates on-demand hidden WebView PO-token harvesting with SQLite caching
/// and single-flight deduplication.
///
/// Cheap to clone and `Send + Sync` for Tauri `State<PoTokenHarvester>`.
#[derive(Clone)]
pub struct PoTokenHarvester {
    cache: PoTokenCache,
    single_flight: Arc<AsyncMutex<()>>,
    pending: Arc<Mutex<HashMap<String, oneshot::Sender<HarvestedPoToken>>>>,
    timeout: Duration,
    ttl_secs: i64,
}

impl PoTokenHarvester {
    /// Create a harvester backed by `cache` with default 18s timeout and 8h TTL.
    pub fn new(cache: PoTokenCache) -> Self {
        Self {
            cache,
            single_flight: Arc::new(AsyncMutex::new(())),
            pending: Arc::new(Mutex::new(HashMap::new())),
            timeout: DEFAULT_HARVEST_TIMEOUT,
            ttl_secs: DEFAULT_TTL_SECS,
        }
    }

    /// Override the harvest timeout.
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    /// Override the cache TTL (clamped to the 6–12 hour window).
    pub fn with_ttl_secs(mut self, ttl_secs: i64) -> Self {
        self.ttl_secs = clamp_ttl_secs(ttl_secs);
        self
    }

    /// Access the underlying SQLite [`PoTokenCache`].
    pub fn cache(&self) -> &PoTokenCache {
        &self.cache
    }

    /// Deliver a PO token received from the `record_harvested_po_token` Tauri command
    /// to any waiting harvest request.
    ///
    /// Returns `Ok(true)` if a pending waiter received the token.
    pub fn submit_harvested(&self, payload: HarvestedPoToken) -> Result<bool, String> {
        let mut map = self
            .pending
            .lock()
            .map_err(|e| format!("Harvester pending lock poisoned: {e}"))?;

        let sender = map.remove(&payload.video_id).or_else(|| {
            if map.len() == 1 {
                let key = map.keys().next().cloned()?;
                map.remove(&key)
            } else {
                None
            }
        });

        if let Some(tx) = sender {
            let _ = tx.send(payload);
            Ok(true)
        } else {
            Ok(false)
        }
    }

    /// Return a valid cached PO token if available, otherwise harvest one via a
    /// temporary hidden OS WebView (deduplicated via single-flight mutex) and
    /// persist it into SQLite.
    ///
    /// Set `force_refresh = true` to bypass and invalidate the cached entry
    /// (e.g., on HTTP 403 / PO-token rejection retry).
    pub async fn get_or_harvest(
        &self,
        app: &AppHandle,
        video_id: &str,
        client_name: &str,
        cache_key: &str,
        force_refresh: bool,
    ) -> Result<CachedPoToken, String> {
        // Fast path: check SQLite cache without acquiring the single-flight lock.
        if !force_refresh {
            if let Ok(Some(hit)) = self.cache.get_valid(cache_key) {
                debug!(cache_key = %cache_key, "Returning cached PO token without spawning WebView");
                return Ok(hit);
            }
        }

        // Single-flight guard: only one WebView harvest runs at a time.
        let _flight_guard = self.single_flight.lock().await;

        if force_refresh {
            let _ = self.cache.invalidate(cache_key);
        } else if let Ok(Some(hit)) = self.cache.get_valid(cache_key) {
            debug!(
                cache_key = %cache_key,
                "Cache populated while waiting for single-flight lock; skipping WebView spawn"
            );
            return Ok(hit);
        }

        let harvested = self.harvest_via_webview(app, video_id).await?;
        let visitor_data = harvested.visitor_data.as_deref().unwrap_or("");
        let cached = self
            .cache
            .upsert(
                cache_key,
                &harvested.po_token,
                visitor_data,
                client_name,
                Some(self.ttl_secs),
            )
            .map_err(|e| format!("Failed to persist harvested PO token: {e}"))?;

        Ok(cached)
    }

    /// Spawn a temporary hidden WebView for `video_id`, wait up to `self.timeout`
    /// for the IPC callback, and unconditionally close/destroy the WebView.
    pub async fn harvest_via_webview(
        &self,
        #[allow(unused_variables)] app: &AppHandle,
        video_id: &str,
    ) -> Result<HarvestedPoToken, String> {
        let vid = video_id.trim();
        if vid.is_empty() {
            return Err("video_id must not be empty for PO-token harvesting".to_string());
        }

        info!(video_id = %vid, "Initiating on-demand PO-token harvest via hidden WebView");

        let (tx, rx) = oneshot::channel();
        {
            let mut map = self
                .pending
                .lock()
                .map_err(|e| format!("Harvester pending lock poisoned: {e}"))?;
            map.insert(vid.to_string(), tx);
        }

        // Ensure the pending entry is always removed on any exit path (including cancellation).
        struct PendingCleanupGuard {
            pending: Arc<Mutex<HashMap<String, oneshot::Sender<HarvestedPoToken>>>>,
            key: String,
        }
        impl Drop for PendingCleanupGuard {
            fn drop(&mut self) {
                if let Ok(mut map) = self.pending.lock() {
                    map.remove(&self.key);
                }
            }
        }
        let _pending_guard = PendingCleanupGuard {
            pending: Arc::clone(&self.pending),
            key: vid.to_string(),
        };

        #[cfg(desktop)]
        {
            use tauri::{WebviewUrl, WebviewWindow, WebviewWindowBuilder};

            // Guarantees the temporary WebView is closed/destroyed even if the
            // future is dropped early (cancellation/timeout/error).
            struct WebviewCleanupGuard(Option<WebviewWindow>);
            impl Drop for WebviewCleanupGuard {
                fn drop(&mut self) {
                    if let Some(webview) = self.0.take() {
                        let _ = webview.close();
                    }
                }
            }

            let url_str = format!("https://www.youtube.com/watch?v={vid}");
            let parsed_url: tauri::Url =
                url_str.parse().map_err(|e| format!("Invalid URL: {e}"))?;
            let window_label = format!("po-harvester-{}", uuid::Uuid::new_v4());

            let webview = WebviewWindowBuilder::new(
                app,
                &window_label,
                WebviewUrl::External(parsed_url),
            )
            .visible(false)
            .skip_taskbar(true)
            .initialization_script(PO_HARVEST_HOOK_SCRIPT)
            .build()
            .map_err(|e| format!("Failed to create temporary harvester WebView: {e}"))?;

            let mut guard = WebviewCleanupGuard(Some(webview));

            let result = tokio::time::timeout(self.timeout, rx).await;

            // Unconditionally close the temporary WebView immediately on exit.
            if let Some(wv) = guard.0.take() {
                let _ = wv.close();
            }

            match result {
                Ok(Ok(token)) => {
                    info!(
                        video_id = %vid,
                        token_len = token.po_token.len(),
                        "Successfully harvested PO token via temporary WebView"
                    );
                    Ok(token)
                }
                Ok(Err(_)) => Err("PO-token harvest channel dropped without a token".to_string()),
                Err(_) => {
                    warn!(
                        video_id = %vid,
                        timeout_secs = self.timeout.as_secs(),
                        "PO-token harvest timed out"
                    );
                    Err(format!(
                        "PO-token harvest timed out after {}s",
                        self.timeout.as_secs()
                    ))
                }
            }
        }

        #[cfg(not(desktop))]
        {
            drop(rx);
            Err("On-demand OS WebView PO-token harvester is currently enabled on desktop platforms".to_string())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn submit_harvested_matches_exact_video_id() {
        let cache = PoTokenCache::in_memory().expect("in-memory cache");
        let harvester = PoTokenHarvester::new(cache);

        let (tx, mut rx) = oneshot::channel();
        harvester
            .pending
            .lock()
            .expect("lock")
            .insert("vid123".to_string(), tx);

        let payload = HarvestedPoToken {
            video_id: "vid123".to_string(),
            po_token: "pot_abc".to_string(),
            visitor_data: Some("vis_xyz".to_string()),
            source: "webview_harvest".to_string(),
        };

        assert!(harvester.submit_harvested(payload.clone()).expect("submit"));
        let received = rx.try_recv().expect("expected token");
        assert_eq!(received.po_token, "pot_abc");
        assert_eq!(received.visitor_data.as_deref(), Some("vis_xyz"));
    }

    #[test]
    fn submit_harvested_falls_back_when_single_pending_entry() {
        let cache = PoTokenCache::in_memory().expect("in-memory cache");
        let harvester = PoTokenHarvester::new(cache);

        let (tx, mut rx) = oneshot::channel();
        harvester
            .pending
            .lock()
            .expect("lock")
            .insert("expected_vid".to_string(), tx);

        let payload = HarvestedPoToken {
            video_id: "".to_string(),
            po_token: "pot_single".to_string(),
            visitor_data: None,
            source: "webview_harvest".to_string(),
        };

        assert!(harvester.submit_harvested(payload).expect("submit"));
        let received = rx.try_recv().expect("expected token");
        assert_eq!(received.po_token, "pot_single");
    }

    #[test]
    fn harvester_respects_ttl_clamping() {
        let cache = PoTokenCache::in_memory().expect("in-memory cache");
        let short = PoTokenHarvester::new(cache.clone()).with_ttl_secs(120);
        let long = PoTokenHarvester::new(cache).with_ttl_secs(99 * 3600);
        assert_eq!(short.ttl_secs, 6 * 3600);
        assert_eq!(long.ttl_secs, 12 * 3600);
    }
}
