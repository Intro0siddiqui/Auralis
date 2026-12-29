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
use std::sync::{Arc, Mutex, OnceLock, RwLock};
use std::time::Duration;
#[cfg(feature = "tauri-ui")]
pub type HarvesterAppContext = tauri::AppHandle;
#[cfg(not(feature = "tauri-ui"))]
pub type HarvesterAppContext = ();
use tokio::sync::{oneshot, Mutex as AsyncMutex};
#[cfg(any(all(feature = "tauri-ui", desktop), target_os = "android"))]
use tracing::warn;
use tracing::{debug, info};

/// Default timeout for a single hidden WebView PO-token harvest.
pub const DEFAULT_HARVEST_TIMEOUT: Duration = Duration::from_secs(18);

/// Injection script run inside the temporary YouTube watch-page WebView.
///
/// Mirrors the existing hook in `src/commands/attestation.rs`: intercepts
/// `fetch` and `XMLHttpRequest.prototype.send` JSON payloads carrying
/// `serviceIntegrityDimensions.poToken`, reads `window.ytcfg.get('VISITOR_DATA')`,
/// and reports them back to Rust via the `record_harvested_po_token` command.
pub const PO_HARVEST_HOOK_SCRIPT: &str = r#"
    (async () => {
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

        function parseBody(text) {
            if (!text || reported) return;
            try {
                const parsed = JSON.parse(text);
                const pot = parsed && parsed.serviceIntegrityDimensions ? parsed.serviceIntegrityDimensions.poToken : null;
                const vd = parsed && parsed.context && parsed.context.client ? parsed.context.client.visitorData : null;
                if (pot) notify(pot, vd, parsed.videoId);
            } catch (_) {}
        }

        async function handleBody(body) {
            if (!body || reported) return;
            try {
                if (typeof body === 'string') {
                    parseBody(body);
                    return;
                }
                if (body instanceof ArrayBuffer) {
                    parseBody(new TextDecoder().decode(body));
                    return;
                }
                if (typeof Uint8Array !== 'undefined' && body instanceof Uint8Array) {
                    parseBody(new TextDecoder().decode(body));
                    return;
                }
                if (typeof Blob !== 'undefined' && body instanceof Blob) {
                    const text = await body.text();
                    parseBody(text);
                    return;
                }
                if (typeof URLSearchParams !== 'undefined' && typeof body.toString === 'function') {
                    const text = body.toString();
                    if (text && text !== '[object Blob]') parseBody(text);
                }
            } catch (_) {}
        }

        const _origFetch = window.fetch;
        if (typeof _origFetch === 'function') {
            const _hookFetch = function(...args) {
                const [first, cfg] = args;
                // Parse the request synchronously when it is passed directly as a body.
                if (cfg && typeof cfg.body === 'string') parseBody(cfg.body);
                if (typeof first !== 'string' && first && typeof first === 'object') {
                    if (typeof first.clone === 'function' && cfg === undefined) {
                        first.clone().text().then((text) => parseBody(text)).catch(() => {});
                    } else if (!(first instanceof Blob) && !(first instanceof URLSearchParams)) {
                        handleBody(first);
                    }
                } else if (typeof first === 'string' && cfg && typeof cfg.body === 'string') {
                    parseBody(cfg.body);
                }
                return _origFetch.apply(this, args);
            };
            window.fetch = _hookFetch;
            window.fetch.__auralis_hook_original = _origFetch;
        }

        const _origSend = XMLHttpRequest.prototype.send;
        XMLHttpRequest.prototype.send = function(body) {
            handleBody(body);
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

type PendingHarvestSender = oneshot::Sender<Result<HarvestedPoToken, String>>;

/// Process-wide handle to the active [`PoTokenHarvester`] so Android JNI
/// callbacks can deliver harvested PO tokens or harvest errors back to Rust.
static ACTIVE_HARVESTER: OnceLock<RwLock<Option<Arc<PoTokenHarvester>>>> = OnceLock::new();

fn active_harvester_slot() -> &'static RwLock<Option<Arc<PoTokenHarvester>>> {
    ACTIVE_HARVESTER.get_or_init(|| RwLock::new(None))
}

/// Register `harvester` as the active harvester targeted by Android JNI callbacks.
pub fn register_active_harvester(harvester: Arc<PoTokenHarvester>) {
    if let Ok(mut slot) = active_harvester_slot().write() {
        *slot = Some(harvester);
    }
}

/// Return a clone of the currently registered active harvester, if any.
pub fn active_harvester() -> Option<Arc<PoTokenHarvester>> {
    active_harvester_slot()
        .read()
        .ok()
        .and_then(|slot| slot.clone())
}

/// Deliver a harvested PO token to the globally registered harvester.
pub fn submit_global_harvested(payload: HarvestedPoToken) -> Result<bool, String> {
    let Some(harvester) = active_harvester() else {
        return Err("No active PoTokenHarvester registered".to_string());
    };
    harvester.submit_harvested(payload)
}

/// Deliver a harvest error to the globally registered harvester.
pub fn fail_global_harvest(video_id: &str, error: &str) -> Result<bool, String> {
    let Some(harvester) = active_harvester() else {
        return Err("No active PoTokenHarvester registered".to_string());
    };
    harvester.fail_harvest(video_id, error)
}

/// Coordinates on-demand hidden WebView PO-token harvesting with SQLite caching
/// and single-flight deduplication.
///
/// Cheap to clone and `Send + Sync` for Tauri `State<PoTokenHarvester>`.
#[derive(Clone)]
pub struct PoTokenHarvester {
    cache: PoTokenCache,
    single_flight: Arc<AsyncMutex<()>>,
    pending: Arc<Mutex<HashMap<String, PendingHarvestSender>>>,
    timeout: Duration,
    ttl_secs: i64,
}

impl PoTokenHarvester {
    /// Create a harvester backed by `cache` with default 18s timeout and 8h TTL,
    /// and register it globally so Android JNI callbacks can reach it.
    pub fn new(cache: PoTokenCache) -> Self {
        let harvester = Self {
            cache,
            single_flight: Arc::new(AsyncMutex::new(())),
            pending: Arc::new(Mutex::new(HashMap::new())),
            timeout: DEFAULT_HARVEST_TIMEOUT,
            ttl_secs: DEFAULT_TTL_SECS,
        };
        register_active_harvester(Arc::new(harvester.clone()));
        harvester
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

    fn take_pending_sender(&self, video_id: &str) -> Result<Option<PendingHarvestSender>, String> {
        let mut map = self
            .pending
            .lock()
            .map_err(|e| format!("Harvester pending lock poisoned: {e}"))?;

        let sender = map.remove(video_id).or_else(|| {
            if map.len() == 1 {
                let key = map.keys().next().cloned()?;
                map.remove(&key)
            } else {
                None
            }
        });
        Ok(sender)
    }

    /// Deliver a PO token received from the `record_harvested_po_token` Tauri command
    /// or Android JNI callback to any waiting harvest request.
    ///
    /// Returns `Ok(true)` if a pending waiter received the token.
    pub fn submit_harvested(&self, payload: HarvestedPoToken) -> Result<bool, String> {
        if let Some(tx) = self.take_pending_sender(&payload.video_id)? {
            let _ = tx.send(Ok(payload));
            Ok(true)
        } else {
            Ok(false)
        }
    }

    /// Deliver a harvest error received from the Android WebView bridge to any
    /// waiting harvest request so callers fail fast instead of waiting for timeout.
    ///
    /// Returns `Ok(true)` if a pending waiter received the error.
    pub fn fail_harvest(&self, video_id: &str, error: &str) -> Result<bool, String> {
        if let Some(tx) = self.take_pending_sender(video_id)? {
            let _ = tx.send(Err(error.to_string()));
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
        app: &HarvesterAppContext,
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
        #[allow(unused_variables)] app: &HarvesterAppContext,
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
            pending: Arc<Mutex<HashMap<String, PendingHarvestSender>>>,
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

        #[cfg(all(feature = "tauri-ui", desktop))]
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

            let webview =
                WebviewWindowBuilder::new(app, &window_label, WebviewUrl::External(parsed_url))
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
                Ok(Ok(Ok(token))) => {
                    info!(
                        video_id = %vid,
                        token_len = token.po_token.len(),
                        "Successfully harvested PO token via temporary WebView"
                    );
                    Ok(token)
                }
                Ok(Ok(Err(err))) => Err(err),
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

        #[cfg(target_os = "android")]
        {
            let timeout_ms = self.timeout.as_millis().min(i64::MAX as u128) as i64;
            android_bridge::start_harvest(vid, timeout_ms)?;

            match tokio::time::timeout(self.timeout, rx).await {
                Ok(Ok(Ok(token))) => {
                    info!(
                        video_id = %vid,
                        token_len = token.po_token.len(),
                        "Successfully harvested PO token via Android hidden WebView"
                    );
                    Ok(token)
                }
                Ok(Ok(Err(err))) => {
                    warn!(video_id = %vid, error = %err, "Android PO-token harvest failed");
                    Err(err)
                }
                Ok(Err(_)) => Err("PO-token harvest channel dropped without a token".to_string()),
                Err(_) => {
                    warn!(
                        video_id = %vid,
                        timeout_secs = self.timeout.as_secs(),
                        "Android PO-token harvest timed out"
                    );
                    Err(format!(
                        "PO-token harvest timed out after {}s",
                        self.timeout.as_secs()
                    ))
                }
            }
        }

        #[cfg(all(not(all(feature = "tauri-ui", desktop)), not(target_os = "android")))]
        {
            drop(rx);
            Err("On-demand OS WebView PO-token harvester is currently enabled on desktop and Android platforms".to_string())
        }
    }
}

#[cfg(target_os = "android")]
mod android_bridge {
    use super::{fail_global_harvest, submit_global_harvested, HarvestedPoToken};
    use crate::infrastructure::media::po_token_cache::clamp_ttl_secs;
    use jni::{
        objects::{GlobalRef, JClass, JString, JValue},
        sys::jlong,
        JNIEnv, JavaVM,
    };
    use std::sync::OnceLock;
    use tracing::{debug, warn};

    const BRIDGE_CLASS: &str = "com/auralis/v2/PoTokenHarvesterBridge";
    static BRIDGE_CLASS_REF: OnceLock<GlobalRef> = OnceLock::new();
    static VM: OnceLock<Option<JavaVM>> = OnceLock::new();

    fn cached_vm() -> Option<&'static JavaVM> {
        VM.get_or_init(|| {
            let ptr = crate::android_jni::INITIAL_VM.load(std::sync::atomic::Ordering::SeqCst);
            if ptr.is_null() {
                warn!(
                    "Android JavaVM not captured in JNI_OnLoad; PO-token harvester bridge disabled"
                );
                return None;
            }
            // SAFETY: `ptr` was captured from the live JavaVM in `JNI_OnLoad` (lib.rs).
            unsafe { JavaVM::from_raw(ptr as *mut jni::sys::JavaVM) }.ok()
        })
        .as_ref()
    }

    fn class_via_app_loader(env: &mut JNIEnv<'_>, slashed: &str) -> jni::errors::Result<GlobalRef> {
        let activity_thread = env.find_class("android/app/ActivityThread")?;
        let app = env
            .call_static_method(
                activity_thread,
                "currentApplication",
                "()Landroid/app/Application;",
                &[],
            )?
            .l()?;
        if app.is_null() {
            return Err(jni::errors::Error::NullPtr("currentApplication"));
        }
        let loader = env
            .call_method(app, "getClassLoader", "()Ljava/lang/ClassLoader;", &[])?
            .l()?;
        let dotted = env.new_string(slashed.replace('/', "."))?;
        let class = env
            .call_method(
                loader,
                "loadClass",
                "(Ljava/lang/String;)Ljava/lang/Class;",
                &[JValue::Object(&dotted)],
            )?
            .l()?;
        env.new_global_ref(class)
    }

    fn bridge_class(env: &mut JNIEnv<'_>) -> jni::errors::Result<&'static GlobalRef> {
        if let Some(cached) = BRIDGE_CLASS_REF.get() {
            return Ok(cached);
        }
        let global = match env
            .find_class(BRIDGE_CLASS)
            .and_then(|class| env.new_global_ref(class))
        {
            Ok(global) => global,
            Err(_) => {
                let _ = env.exception_clear();
                class_via_app_loader(env, BRIDGE_CLASS)?
            }
        };
        Ok(BRIDGE_CLASS_REF.get_or_init(move || global))
    }

    pub(super) fn start_harvest(video_id: &str, timeout_ms: i64) -> Result<(), String> {
        let vm = cached_vm().ok_or_else(|| "Android JavaVM unavailable".to_string())?;
        let mut env = vm
            .attach_current_thread()
            .map_err(|e| format!("Failed to attach thread to JavaVM: {e}"))?;

        let class = bridge_class(&mut env).map_err(|e| {
            let _ = env.exception_clear();
            format!("Failed to resolve {BRIDGE_CLASS}: {e}")
        })?;
        let vid_jstr = env
            .new_string(video_id)
            .map_err(|e| format!("Failed to allocate JNI videoId string: {e}"))?;

        env.call_static_method(
            class,
            "startHarvest",
            "(Ljava/lang/String;J)V",
            &[JValue::Object(&vid_jstr), JValue::Long(timeout_ms)],
        )
        .map_err(|e| {
            let _ = env.exception_describe();
            let _ = env.exception_clear();
            format!("PoTokenHarvesterBridge.startHarvest failed: {e}")
        })?;

        Ok(())
    }

    #[no_mangle]
    #[allow(non_snake_case)]
    pub extern "system" fn Java_com_auralis_v2_PoTokenHarvesterBridge_nativeSubmitHarvested<
        'local,
    >(
        mut env: JNIEnv<'local>,
        _class: JClass<'local>,
        video_id: JString<'local>,
        po_token: JString<'local>,
        visitor_data: JString<'local>,
        ttl_secs: jlong,
    ) {
        let vid: String = env
            .get_string(&video_id)
            .map(Into::into)
            .unwrap_or_default();
        let pot: String = env
            .get_string(&po_token)
            .map(Into::into)
            .unwrap_or_default();
        let vd: String = env
            .get_string(&visitor_data)
            .map(Into::into)
            .unwrap_or_default();

        if pot.is_empty() {
            let _ = fail_global_harvest(&vid, "Empty PO token received from Android WebView");
            return;
        }

        let _clamped_ttl = if ttl_secs > 0 {
            Some(clamp_ttl_secs(ttl_secs))
        } else {
            None
        };

        let payload = HarvestedPoToken {
            video_id: vid.clone(),
            po_token: pot,
            visitor_data: if vd.is_empty() { None } else { Some(vd) },
            source: "android_webview_harvest".to_string(),
        };

        match submit_global_harvested(payload) {
            Ok(delivered) => {
                debug!(
                    video_id = %vid,
                    delivered,
                    "Processed nativeSubmitHarvested callback"
                );
            }
            Err(e) => {
                warn!(video_id = %vid, error = %e, "Failed to deliver Android harvested PO token");
            }
        }
    }

    #[no_mangle]
    #[allow(non_snake_case)]
    pub extern "system" fn Java_com_auralis_v2_PoTokenHarvesterBridge_nativeFailHarvest<'local>(
        mut env: JNIEnv<'local>,
        _class: JClass<'local>,
        video_id: JString<'local>,
        error: JString<'local>,
    ) {
        let vid: String = env
            .get_string(&video_id)
            .map(Into::into)
            .unwrap_or_default();
        let err: String = env
            .get_string(&error)
            .map(Into::into)
            .unwrap_or_else(|_| "Unknown Android WebView harvest error".to_string());

        match fail_global_harvest(&vid, &err) {
            Ok(delivered) => {
                debug!(
                    video_id = %vid,
                    delivered,
                    error = %err,
                    "Processed nativeFailHarvest callback"
                );
            }
            Err(e) => {
                warn!(video_id = %vid, error = %e, "Failed to deliver Android harvest error");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    static GLOBAL_REGISTRY_TEST_LOCK: Mutex<()> = Mutex::new(());

    #[test]
    fn submit_harvested_matches_exact_video_id() {
        let _guard = GLOBAL_REGISTRY_TEST_LOCK.lock().expect("test lock");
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
        let received = rx
            .try_recv()
            .expect("expected token")
            .expect("expected Ok token");
        assert_eq!(received.po_token, "pot_abc");
        assert_eq!(received.visitor_data.as_deref(), Some("vis_xyz"));
    }

    #[test]
    fn submit_harvested_falls_back_when_single_pending_entry() {
        let _guard = GLOBAL_REGISTRY_TEST_LOCK.lock().expect("test lock");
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
        let received = rx
            .try_recv()
            .expect("expected token")
            .expect("expected Ok token");
        assert_eq!(received.po_token, "pot_single");
    }

    #[test]
    fn global_registry_dispatches_submit_and_fail() {
        let _guard = GLOBAL_REGISTRY_TEST_LOCK.lock().expect("test lock");
        let cache = PoTokenCache::in_memory().expect("in-memory cache");
        let harvester = PoTokenHarvester::new(cache);

        // 1. Submit via global registry
        let (tx_ok, mut rx_ok) = oneshot::channel();
        harvester
            .pending
            .lock()
            .expect("lock")
            .insert("vid_ok".to_string(), tx_ok);

        let payload = HarvestedPoToken {
            video_id: "vid_ok".to_string(),
            po_token: "pot_global".to_string(),
            visitor_data: Some("vis_global".to_string()),
            source: "android_webview_harvest".to_string(),
        };
        assert!(submit_global_harvested(payload).expect("global submit"));
        let received = rx_ok
            .try_recv()
            .expect("expected message")
            .expect("expected Ok token");
        assert_eq!(received.po_token, "pot_global");
        assert_eq!(received.visitor_data.as_deref(), Some("vis_global"));

        // 2. Fail via global registry
        let (tx_err, mut rx_err) = oneshot::channel();
        harvester
            .pending
            .lock()
            .expect("lock")
            .insert("vid_err".to_string(), tx_err);

        assert!(fail_global_harvest("vid_err", "WebView timeout").expect("global fail"));
        let err = rx_err
            .try_recv()
            .expect("expected message")
            .expect_err("expected Err");
        assert_eq!(err, "WebView timeout");
    }

    #[test]
    fn harvester_respects_ttl_clamping() {
        let _guard = GLOBAL_REGISTRY_TEST_LOCK.lock().expect("test lock");
        let cache = PoTokenCache::in_memory().expect("in-memory cache");
        let short = PoTokenHarvester::new(cache.clone()).with_ttl_secs(120);
        let long = PoTokenHarvester::new(cache).with_ttl_secs(99 * 3600);
        assert_eq!(short.ttl_secs, 6 * 3600);
        assert_eq!(long.ttl_secs, 12 * 3600);
    }
}
