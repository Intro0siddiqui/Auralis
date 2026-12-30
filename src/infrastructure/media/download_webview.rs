//! Platform-neutral hidden WebView host for download attestation.
//!
//! The Tauri-free native app has no Tauri runtime to create a hidden
//! `WebviewWindow` for PO-token harvesting. This module defines the seam the
//! download pipeline depends on, [`DownloadWebViewHost`], together with:
//!
//! - **Android**: [`AndroidDownloadWebViewHost`] delegates to the existing
//!   standalone Android WebView bridge (`scripts/android/PoTokenHarvesterBridge.kt`)
//!   through [`PoTokenHarvester::harvest_via_webview`]. The Kotlin side owns the
//!   invisible 1x1 `WebView`, injects the fetch/XHR hook, and calls back into
//!   Rust over the `PoTokenHarvesterBridge` JNI entry points. No Tauri runtime
//!   is involved.
//! - **Desktop (Linux, optional `desktop-webview` feature)**:
//!   [`DesktopDownloadWebViewHost`] owns a lazily started, process-wide GTK
//!   main-loop worker thread. Each harvest builds a hidden offscreen
//!   `wry`/WebKitGTK WebView on that worker, injects the standalone IPC bridge
//!   plus [`crate::infrastructure::media::po_token_harvester::PO_HARVEST_HOOK_SCRIPT`],
//!   loads [`DownloadWebViewRequest::watch_url`], intercepts the player request
//!   payload containing `po_token` + `visitor_data`, and unconditionally
//!   destroys the WebView before returning or timing out. Without the feature
//!   (or on non-Linux hosts) it remains an explicit unavailable placeholder.
//! - **Tests / injection**: [`MockDownloadWebViewHost`] and
//!   [`UnavailableDownloadWebViewHost`] are dependency-free hosts for callers
//!   and unit tests that need to exercise the trait without a platform WebView.

use std::sync::atomic::{AtomicBool, Ordering};
#[cfg(any(target_os = "android", test))]
use std::sync::Arc;
use std::sync::Mutex;

use async_trait::async_trait;

use crate::infrastructure::media::po_token_harvester::HarvestedPoToken;
#[cfg(target_os = "android")]
use crate::infrastructure::media::po_token_harvester::{
    register_active_harvester, HarvesterAppContext, PoTokenHarvester,
};

/// Reason reported by the desktop placeholder until a hidden `wry`/WebKitGTK
/// WebView host is wired into the Tauri-free native build.
#[cfg(not(all(target_os = "linux", feature = "desktop-webview")))]
const DESKTOP_UNAVAILABLE_REASON: &str = "desktop hidden WebView host is not wired yet; \
    a hidden wry/WebKitGTK WebView will plug into DesktopDownloadWebViewHost::harvest_po_token";

/// Whether a [`DownloadWebViewHost`] can currently spawn a hidden WebView.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DownloadWebViewAvailability {
    /// The host is ready to accept harvest requests.
    Available,
    /// The host cannot harvest right now; the string explains why.
    Unavailable(String),
}

impl DownloadWebViewAvailability {
    /// Convenience constructor for [`Self::Unavailable`].
    pub fn unavailable(reason: impl Into<String>) -> Self {
        Self::Unavailable(reason.into())
    }

    /// Returns `true` only for [`Self::Available`].
    pub fn is_available(&self) -> bool {
        matches!(self, Self::Available)
    }

    /// Return the unavailability reason, if any.
    pub fn reason(&self) -> Option<&str> {
        match self {
            Self::Available => None,
            Self::Unavailable(reason) => Some(reason),
        }
    }
}

/// Errors produced by a hidden download WebView host.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum DownloadWebViewError {
    /// No platform WebView is available (or the host was shut down).
    #[error("download WebView host unavailable: {0}")]
    Unavailable(String),

    /// The supplied target was not a valid video id or supported YouTube URL.
    #[error("invalid WebView harvest target: {0}")]
    InvalidTarget(String),

    /// The WebView loaded but harvesting failed, timed out, or returned no token.
    #[error("PO-token harvest failed: {0}")]
    HarvestFailed(String),

    /// The host was shut down and refuses new harvests.
    #[error("download WebView host has been shut down")]
    ShutDown,
}

/// A request to harvest a PO token for a video id or YouTube URL.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DownloadWebViewRequest {
    target: String,
}

impl DownloadWebViewRequest {
    /// Build a request from either a raw video id or a supported YouTube URL.
    pub fn new(target: impl Into<String>) -> Self {
        Self {
            target: target.into(),
        }
    }

    /// Build a request from a raw video id.
    pub fn for_video_id(video_id: impl Into<String>) -> Self {
        Self::new(video_id)
    }

    /// Build a request from a YouTube watch/short/shorts/embed/live URL.
    pub fn for_url(url: impl Into<String>) -> Self {
        Self::new(url)
    }

    /// The raw target string supplied by the caller.
    pub fn target(&self) -> &str {
        &self.target
    }

    /// Resolve the target to a bare YouTube video id.
    pub fn resolve_video_id(&self) -> Result<String, DownloadWebViewError> {
        resolve_video_id(&self.target)
    }

    /// Build the canonical YouTube watch URL for this target.
    pub fn watch_url(&self) -> Result<String, DownloadWebViewError> {
        let video_id = self.resolve_video_id()?;
        Ok(format!("https://www.youtube.com/watch?v={video_id}"))
    }
}

/// Resolve a raw video id or supported YouTube URL to a bare video id.
pub fn resolve_video_id(target: &str) -> Result<String, DownloadWebViewError> {
    let trimmed = target.trim();
    if trimmed.is_empty() {
        return Err(DownloadWebViewError::InvalidTarget(
            "target must not be empty".to_string(),
        ));
    }

    // Raw id: no URL structure, only YouTube-id-safe characters.
    if !trimmed.contains("://")
        && !trimmed.contains('/')
        && !trimmed.contains('?')
        && !trimmed.contains('#')
    {
        if is_valid_video_id(trimmed) {
            return Ok(trimmed.to_string());
        }
        return Err(DownloadWebViewError::InvalidTarget(format!(
            "expected a YouTube video id or URL, got {trimmed:?}"
        )));
    }

    let normalized = if trimmed.starts_with("//") {
        format!("https:{trimmed}")
    } else if !trimmed.contains("://") {
        format!("https://{trimmed}")
    } else {
        trimmed.to_string()
    };
    let parsed = reqwest::Url::parse(&normalized).map_err(|e| {
        DownloadWebViewError::InvalidTarget(format!("could not parse target URL: {e}"))
    })?;

    let host = parsed
        .host_str()
        .ok_or_else(|| DownloadWebViewError::InvalidTarget("URL has no host".to_string()))?
        .to_ascii_lowercase();
    let host = host.strip_prefix("www.").unwrap_or(&host);

    let candidate = match host {
        "youtu.be" => parsed
            .path_segments()
            .and_then(|mut segments| segments.next())
            .map(str::to_string),
        "youtube.com" | "m.youtube.com" | "music.youtube.com" | "youtube-nocookie.com" => {
            let path = parsed.path().trim_matches('/');
            let segments: Vec<&str> = if path.is_empty() {
                Vec::new()
            } else {
                path.split('/').collect()
            };
            match segments.as_slice() {
                ["watch", ..] => parsed
                    .query_pairs()
                    .find(|(key, _)| key == "v")
                    .map(|(_, value)| value.into_owned()),
                [first, second, ..] if matches!(*first, "shorts" | "embed" | "live" | "v") => {
                    Some((*second).to_string())
                }
                _ => parsed
                    .query_pairs()
                    .find(|(key, _)| key == "v")
                    .map(|(_, value)| value.into_owned()),
            }
        }
        other => {
            return Err(DownloadWebViewError::InvalidTarget(format!(
                "unsupported host {other:?}; expected youtube.com or youtu.be"
            )));
        }
    };

    match candidate {
        Some(video_id) if is_valid_video_id(&video_id) => Ok(video_id),
        Some(video_id) => Err(DownloadWebViewError::InvalidTarget(format!(
            "extracted video id {video_id:?} is not valid"
        ))),
        None => Err(DownloadWebViewError::InvalidTarget(
            "URL does not contain a video id".to_string(),
        )),
    }
}

fn is_valid_video_id(video_id: &str) -> bool {
    !video_id.is_empty()
        && video_id.len() <= 64
        && video_id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// Validate a payload returned by a platform WebView and fill in the requested
/// video id when the page hook could not determine it.
fn finalize_harvested_token(
    requested_video_id: &str,
    mut token: HarvestedPoToken,
) -> Result<HarvestedPoToken, DownloadWebViewError> {
    if token.po_token.trim().is_empty() {
        return Err(DownloadWebViewError::HarvestFailed(
            "WebView returned an empty PO token".to_string(),
        ));
    }
    if token.video_id.trim().is_empty() {
        token.video_id = requested_video_id.to_string();
    }
    Ok(token)
}

/// Platform-neutral hidden WebView host used by the download pipeline.
#[async_trait]
pub trait DownloadWebViewHost: Send + Sync {
    /// Current availability of the platform WebView host.
    fn availability(&self) -> DownloadWebViewAvailability;

    /// Convenience check for [`Self::availability`].
    fn is_available(&self) -> bool {
        self.availability().is_available()
    }

    /// Open a hidden WebView for `request`'s video, harvest its PO token and
    /// visitor data, and always tear the WebView down before returning.
    async fn harvest_po_token(
        &self,
        request: &DownloadWebViewRequest,
    ) -> Result<HarvestedPoToken, DownloadWebViewError>;

    /// Release any host resources and reject future harvests. Per-request
    /// WebViews are already torn down by [`Self::harvest_po_token`].
    async fn shutdown(&self);
}

/// Explicitly unavailable host, useful when a platform host cannot be created.
pub struct UnavailableDownloadWebViewHost {
    reason: String,
    closed: AtomicBool,
}

impl UnavailableDownloadWebViewHost {
    /// Create an unavailable host that reports `reason`.
    pub fn new(reason: impl Into<String>) -> Self {
        Self {
            reason: reason.into(),
            closed: AtomicBool::new(false),
        }
    }
}

#[async_trait]
impl DownloadWebViewHost for UnavailableDownloadWebViewHost {
    fn availability(&self) -> DownloadWebViewAvailability {
        if self.closed.load(Ordering::SeqCst) {
            return DownloadWebViewAvailability::unavailable(
                "download WebView host has been shut down",
            );
        }
        DownloadWebViewAvailability::unavailable(self.reason.clone())
    }

    async fn harvest_po_token(
        &self,
        _request: &DownloadWebViewRequest,
    ) -> Result<HarvestedPoToken, DownloadWebViewError> {
        if self.closed.load(Ordering::SeqCst) {
            return Err(DownloadWebViewError::ShutDown);
        }
        Err(DownloadWebViewError::Unavailable(self.reason.clone()))
    }

    async fn shutdown(&self) {
        self.closed.store(true, Ordering::SeqCst);
    }
}

/// Desktop hidden WebView host placeholder used when the optional Linux
/// `desktop-webview` feature is not enabled (or on non-Linux hosts).
///
/// The Linux implementation lives in the `desktop` submodule below and uses a
/// hidden `wry`/WebKitGTK WebView on a dedicated GTK worker thread without any
/// Tauri runtime. Without the feature this host reports
/// [`DownloadWebViewAvailability::Unavailable`] instead of pretending to
/// harvest.
#[cfg(not(all(target_os = "linux", feature = "desktop-webview")))]
pub struct DesktopDownloadWebViewHost {
    inner: UnavailableDownloadWebViewHost,
}

#[cfg(not(all(target_os = "linux", feature = "desktop-webview")))]
impl Default for DesktopDownloadWebViewHost {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(not(all(target_os = "linux", feature = "desktop-webview")))]
impl DesktopDownloadWebViewHost {
    /// Create the desktop placeholder with the standard unavailability reason.
    pub fn new() -> Self {
        Self {
            inner: UnavailableDownloadWebViewHost::new(DESKTOP_UNAVAILABLE_REASON),
        }
    }

    /// Create the placeholder with a custom reason (useful for diagnostics).
    pub fn with_reason(reason: impl Into<String>) -> Self {
        Self {
            inner: UnavailableDownloadWebViewHost::new(reason),
        }
    }
}

#[cfg(not(all(target_os = "linux", feature = "desktop-webview")))]
#[async_trait]
impl DownloadWebViewHost for DesktopDownloadWebViewHost {
    fn availability(&self) -> DownloadWebViewAvailability {
        self.inner.availability()
    }

    async fn harvest_po_token(
        &self,
        request: &DownloadWebViewRequest,
    ) -> Result<HarvestedPoToken, DownloadWebViewError> {
        self.inner.harvest_po_token(request).await
    }

    async fn shutdown(&self) {
        self.inner.shutdown().await;
    }
}

/// Standalone hidden GTK/WebKitGTK WebView host for desktop PO-token
/// harvesting (`desktop-webview` feature on Linux, no Tauri runtime).
///
/// GTK may only be used from the thread that called `gtk::init`, so all WebView
/// creation, event pumping, IPC handling and destruction happen on a single
/// lazily started process-wide worker thread. Each harvest owns a hidden
/// offscreen WebView that is destroyed before the result is sent back, on
/// success, error, timeout, cancellation or host shutdown.
#[cfg(all(target_os = "linux", feature = "desktop-webview"))]
mod desktop {
    use super::*;
    use gtk::prelude::*;
    use std::sync::mpsc::{self, Receiver, Sender};
    use std::sync::{Arc, OnceLock};
    use std::time::{Duration, Instant};
    use wry::{WebViewBuilder, WebViewBuilderExtUnix};

    /// Injected before `PO_HARVEST_HOOK_SCRIPT` to expose the tiny Tauri-shaped
    /// IPC shim the shared hook expects (`window.__TAURI_INTERNALS__.invoke`).
    /// Messages are forwarded as JSON strings through wry's `window.ipc`.
    pub const IPC_BRIDGE_SCRIPT: &str = r#"
        (() => {
            const bridge = {
                invoke: (command, args) => {
                    if (command === 'record_harvested_po_token'
                        && args
                        && args.payload
                        && window.ipc
                        && typeof window.ipc.postMessage === 'function') {
                        try {
                            window.ipc.postMessage(JSON.stringify(args.payload));
                        } catch (_) {}
                    }
                    return Promise.resolve();
                }
            };
            try {
                window.__TAURI_INTERNALS__ = Object.assign({}, window.__TAURI_INTERNALS__, bridge);
            } catch (_) {}
        })();
    "#;

    /// Parse the JSON payload posted by [`IPC_BRIDGE_SCRIPT`] from the injected
    /// fetch/XHR hook.
    pub const DIAGNOSTIC_SCRIPT: &str = r#"
        (() => {
            if (window.__auralisDiagInstalled) return;
            window.__auralisDiagInstalled = true;
            const post = (obj) => {
                try {
                    if (window.ipc && typeof window.ipc.postMessage === 'function') {
                        window.ipc.postMessage(JSON.stringify(Object.assign({__diag: true}, obj)));
                    }
                } catch (_) {}
            };
            const preview = (b) => {
                try {
                    if (typeof b === 'string') return b.slice(0, 600);
                    if (b == null) return null;
                    return '[body:' + Object.prototype.toString.call(b) + ']';
                } catch (_) { return '[unreadable]'; }
            };
            window.addEventListener('error', (e) => post({kind: 'jserror', message: String(e.message), source: String(e.filename)}));
            window.addEventListener('unhandledrejection', (e) => post({kind: 'jserror', message: 'unhandled: ' + String(e.reason)}));
            if (typeof window.Request === 'function') {
                const _OR = window.Request;
                window.Request = new Proxy(_OR, {
                    construct(target, args, newTarget) {
                        try {
                            const input = args[0];
                            const init = args[1];
                            const url = typeof input === 'string' ? input : (input && input.url) || '';
                            if (/\/youtubei\/v1\/player/.test(url)) {
                                post({kind: 'new-request', url: String(url).slice(0,200), initKeys: init && typeof init === 'object' ? Object.keys(init) : null, initBody: init ? preview(init.body) : null, inputCtor: input && input.constructor && input.constructor.name});
                            }
                        } catch (_) {}
                        return Reflect.construct(target, args, target);
                    }
                });
            }
            const _of = window.fetch;
            if (typeof _of === 'function') {
                window.fetch = function(...args) {
                    try {
                        let url = '';
                        let method = '';
                        let body = null;
                        const first = args[0];
                        const isReq = typeof Request === 'function' && first instanceof Request;
                        if (typeof first === 'string') { url = first; const cfg = args[1] || {}; method = cfg.method || 'GET'; body = cfg.body; }
                        else if (first && typeof first.url === 'string') { url = first.url; method = first.method || 'GET'; body = isReq ? null : (args[1] && args[1].body); }
                        const ctype = (isReq && first.headers) ? first.headers.get('content-type') : ((args[1] && args[1].headers && args[1].headers['content-type']) || null);
                        const init = args[1];
                        post({kind: 'fetch', url: String(url).slice(0, 300), method: String(method), isReq, ctype, argc: args.length, reqBodyNull: isReq ? (first.body === null) : null, initKeys: init && typeof init === 'object' ? Object.keys(init).slice(0, 10) : null, initBody: init ? preview(init.body) : null, ctor: first && first.constructor && first.constructor.name, body: preview(body)});
                        if (isReq && args[1] && args[1].body && /\/youtubei\/v1\/player/.test(url)) {
                            post({kind:'fetch-init-text', url: String(url).slice(0,160), text: preview(args[1].body)});
                        }
                        if (isReq && /\/youtubei\/v1\/player/.test(url)) {
                            first.clone().text().then((t) => post({kind:'fetch-text', url: String(url).slice(0,160), text: t.slice(0, 2000)})).catch((e) => post({kind:'fetch-text-err', err: String(e)}));
                        } else if (body && typeof body !== 'string' && /\/youtubei\/v1\/player/.test(url)) {
                            try {
                                const t = (typeof Blob !== 'undefined' && body instanceof Blob) ? null : new TextDecoder().decode(body);
                                if (t) post({kind:'fetch-text', url: String(url).slice(0,160), text: t.slice(0, 2000)});
                            } catch (_) {}
                        }
                    } catch (_) {}
                    return _of.apply(this, args);
                };
            }
            const _os = XMLHttpRequest.prototype.send;
            XMLHttpRequest.prototype.send = function(body) {
                try {
                    post({kind: 'xhr', url: String(this.__diagUrl || '').slice(0, 300), body: preview(body)});
                } catch (_) {}
                return _os.call(this, body);
            };
            const _oo = XMLHttpRequest.prototype.open;
            XMLHttpRequest.prototype.open = function(method, url, ...rest) {
                try { this.__diagUrl = url; } catch (_) {}
                return _oo.call(this, method, url, ...rest);
            };
            const snap = (tag) => {
                try {
                    const v = document.querySelector('video');
                    post({
                        kind: 'snapshot', tag,
                        href: String(location.href),
                        title: String(document.title),
                        ready: String(document.readyState),
                        hasYtcfg: typeof window.ytcfg,
                        hasYtPlayer: typeof window.ytInitialPlayerResponse,
                        ytPlayerKeys: window.ytInitialPlayerResponse ? Object.keys(window.ytInitialPlayerResponse).slice(0, 12) : [],
                        video: v ? {src: String(v.src).slice(0,120), paused: v.paused, readyState: v.readyState, currentTime: v.currentTime} : null,
                        bodyText: (document.body && document.body.innerText || '').slice(0, 300)
                    });
                } catch (e) {}
            };
            setTimeout(() => snap('1s'), 1000);
            setTimeout(() => snap('5s'), 5000);
            setTimeout(() => snap('10s'), 10000);
            setTimeout(() => snap('15s'), 15000);
            document.addEventListener('DOMContentLoaded', () => { snap('domcontentloaded'); try { const v = document.querySelector('video'); if (v) { v.muted = true; v.play().then(() => post({kind:'play', ok:true})).catch((e) => post({kind:'play', ok:false, err:String(e)})); } else post({kind:'play', ok:false, err:'no video'}); } catch (e) { post({kind:'play', ok:false, err:String(e)}); } });
        })();
    "#;

    pub fn parse_ipc_harvest_payload(body: &str) -> Result<HarvestedPoToken, String> {
        let trimmed = body.trim();
        if trimmed.is_empty() {
            return Err("empty desktop WebView IPC payload".to_string());
        }
        serde_json::from_str::<HarvestedPoToken>(trimmed)
            .map_err(|e| format!("invalid desktop WebView IPC payload: {e}"))
    }

    struct DesktopHarvestCommand {
        video_id: String,
        watch_url: String,
        timeout: Duration,
        cancel: Arc<AtomicBool>,
        reply: tokio::sync::oneshot::Sender<Result<HarvestedPoToken, DownloadWebViewError>>,
    }

    #[cfg(test)]
    struct DesktopSmokeLoadCommand {
        url: String,
        timeout: Duration,
        reply: Sender<Result<bool, String>>,
    }

    enum DesktopCommand {
        Harvest(DesktopHarvestCommand),
        #[cfg(test)]
        SmokeLoad(DesktopSmokeLoadCommand),
    }

    struct GtkWorker {
        tx: Sender<DesktopCommand>,
    }

    static GTK_WORKER: OnceLock<Result<GtkWorker, String>> = OnceLock::new();

    fn gtk_worker() -> Result<&'static GtkWorker, String> {
        match GTK_WORKER.get_or_init(start_gtk_worker) {
            Ok(worker) => Ok(worker),
            Err(reason) => Err(reason.clone()),
        }
    }

    pub fn worker_init_error() -> Option<String> {
        match GTK_WORKER.get() {
            Some(Err(reason)) => Some(reason.clone()),
            _ => None,
        }
    }

    fn start_gtk_worker() -> Result<GtkWorker, String> {
        let (cmd_tx, cmd_rx) = mpsc::channel::<DesktopCommand>();
        let (ready_tx, ready_rx) = mpsc::sync_channel::<Result<(), String>>(1);

        std::thread::Builder::new()
            .name("auralis-po-webview".to_string())
            .spawn(move || {
                let init = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    gtk::init()
                        .map_err(|e| format!("failed to initialize GTK for desktop WebView: {e}"))
                }));
                match init {
                    Ok(Ok(())) => {
                        let _ = ready_tx.send(Ok(()));
                        worker_loop(cmd_rx);
                    }
                    Ok(Err(err)) => {
                        let _ = ready_tx.send(Err(err));
                    }
                    Err(_) => {
                        let _ = ready_tx.send(Err(
                            "GTK initialization panicked (GTK may already be initialized on \
                             another thread)"
                                .to_string(),
                        ));
                    }
                }
            })
            .map_err(|e| format!("failed to spawn desktop WebView worker thread: {e}"))?;

        match ready_rx.recv() {
            Ok(Ok(())) => Ok(GtkWorker { tx: cmd_tx }),
            Ok(Err(err)) => Err(err),
            Err(_) => Err("desktop WebView worker exited before GTK initialized".to_string()),
        }
    }

    fn worker_loop(rx: Receiver<DesktopCommand>) {
        while let Ok(command) = rx.recv() {
            match command {
                DesktopCommand::Harvest(command) => handle_harvest_command(command),
                #[cfg(test)]
                DesktopCommand::SmokeLoad(command) => handle_smoke_load_command(command),
            }
        }
    }

    fn pump_gtk() {
        for _ in 0..128 {
            if !gtk::events_pending() {
                break;
            }
            gtk::main_iteration_do(false);
        }
    }

    /// Manual runtime smoke helper: load `url` in a hidden WebView on the
    /// production GTK worker thread and report whether `PageLoadEvent::Finished`
    /// arrived before `timeout`. Test-only; never called from production code.
    #[cfg(test)]
    pub(super) fn smoke_load_url(url: &str, timeout: Duration) -> Result<bool, String> {
        let worker = gtk_worker()?;
        let (reply_tx, reply_rx) = mpsc::channel();
        worker
            .tx
            .send(DesktopCommand::SmokeLoad(DesktopSmokeLoadCommand {
                url: url.to_string(),
                timeout,
                reply: reply_tx,
            }))
            .map_err(|_| "desktop WebView worker is not running".to_string())?;
        match reply_rx.recv_timeout(timeout + Duration::from_secs(2)) {
            Ok(result) => result,
            Err(_) => Err(format!(
                "desktop WebView smoke load timed out after {}s",
                timeout.as_secs()
            )),
        }
    }

    #[cfg(test)]
    fn handle_smoke_load_command(command: DesktopSmokeLoadCommand) {
        let DesktopSmokeLoadCommand {
            url,
            timeout,
            reply,
        } = command;

        let window = gtk::Window::new(gtk::WindowType::Toplevel);
        window.set_decorated(false);
        window.set_skip_taskbar_hint(true);
        window.set_skip_pager_hint(true);
        window.set_accept_focus(false);
        window.set_focus_on_map(false);
        window.set_default_size(1, 1);
        let container = gtk::Fixed::new();
        container.set_size_request(1, 1);
        window.add(&container);

        let loaded = Arc::new(AtomicBool::new(false));
        let loaded_flag = Arc::clone(&loaded);
        let builder = WebViewBuilder::new()
            .with_url(url)
            .with_visible(false)
            .with_focused(false)
            .with_incognito(true)
            .with_on_page_load_handler(move |event, _url| {
                if matches!(event, wry::PageLoadEvent::Finished) {
                    loaded_flag.store(true, Ordering::SeqCst);
                }
            });

        let webview = match builder.build_gtk(&container) {
            Ok(webview) => webview,
            Err(err) => {
                drop(container);
                drop(window);
                pump_gtk();
                let _ = reply.send(Err(format!(
                    "failed to create hidden desktop WebView: {err}"
                )));
                return;
            }
        };

        let deadline = Instant::now() + timeout;
        while !loaded.load(Ordering::SeqCst) && Instant::now() < deadline {
            pump_gtk();
            std::thread::sleep(Duration::from_millis(5));
        }
        let did_load = loaded.load(Ordering::SeqCst);

        drop(webview);
        drop(container);
        drop(window);
        pump_gtk();
        let _ = reply.send(Ok(did_load));
    }

    fn handle_harvest_command(command: DesktopHarvestCommand) {
        let DesktopHarvestCommand {
            video_id,
            watch_url,
            timeout,
            cancel,
            reply,
        } = command;

        if cancel.load(Ordering::SeqCst) {
            let _ = reply.send(Err(DownloadWebViewError::HarvestFailed(
                "desktop WebView harvest was cancelled".to_string(),
            )));
            return;
        }

        let deadline = Instant::now() + timeout;
        let window = gtk::Window::new(gtk::WindowType::Toplevel);
        window.set_decorated(false);
        window.set_skip_taskbar_hint(true);
        window.set_skip_pager_hint(true);
        window.set_accept_focus(false);
        window.set_focus_on_map(false);
        window.set_default_size(1, 1);

        let container = gtk::Fixed::new();
        container.set_size_request(1, 1);
        window.add(&container);

        let result_slot: Arc<Mutex<Option<Result<HarvestedPoToken, String>>>> =
            Arc::new(Mutex::new(None));
        let ipc_slot = Arc::clone(&result_slot);
        let debug_enabled = std::env::var_os("AURALIS_DESKTOP_WEBVIEW_DEBUG").is_some();

        let mut builder = WebViewBuilder::new()
            .with_url(watch_url)
            .with_visible(false)
            .with_focused(false)
            .with_incognito(true)
            .with_initialization_script(IPC_BRIDGE_SCRIPT)
            .with_initialization_script(
                crate::infrastructure::media::po_token_harvester::PO_HARVEST_HOOK_SCRIPT,
            )
            .with_ipc_handler(move |request: wry::http::Request<String>| {
                let body = request.body();
                if debug_enabled {
                    eprintln!("[po-webview] IPC body: {}", &body[..body.len().min(1000)]);
                }
                if debug_enabled
                    && body.trim_start().starts_with('{')
                    && body.contains("\"__diag\"")
                {
                    return;
                }
                let parsed = parse_ipc_harvest_payload(body);
                if let Ok(mut guard) = ipc_slot.lock() {
                    if guard.is_none() {
                        *guard = Some(parsed);
                    }
                }
            });

        if debug_enabled {
            builder = builder
                .with_initialization_script(DIAGNOSTIC_SCRIPT)
                .with_on_page_load_handler(|event, url| {
                    let kind = match event {
                        wry::PageLoadEvent::Started => "started",
                        wry::PageLoadEvent::Finished => "finished",
                    };
                    eprintln!("[po-webview] page load {kind}: {url}");
                });
        }

        let webview = match builder.build_gtk(&container) {
            Ok(webview) => webview,
            Err(err) => {
                drop(container);
                drop(window);
                pump_gtk();
                let _ = reply.send(Err(DownloadWebViewError::HarvestFailed(format!(
                    "failed to create hidden desktop WebView: {err}"
                ))));
                return;
            }
        };

        let outcome = loop {
            if let Ok(mut guard) = result_slot.lock() {
                if let Some(parsed) = guard.take() {
                    break match parsed {
                        Ok(token) => finalize_harvested_token(&video_id, token),
                        Err(err) => Err(DownloadWebViewError::HarvestFailed(err)),
                    };
                }
            }

            if cancel.load(Ordering::SeqCst) {
                break Err(DownloadWebViewError::HarvestFailed(
                    "desktop WebView harvest was cancelled".to_string(),
                ));
            }

            if Instant::now() >= deadline {
                break Err(DownloadWebViewError::HarvestFailed(format!(
                    "desktop WebView harvest timed out after {}s",
                    timeout.as_secs()
                )));
            }

            pump_gtk();
            std::thread::sleep(Duration::from_millis(5));
        };

        // Always tear down the hidden WebView before replying so no WebKit
        // process or GTK widget outlives the harvest on any exit path.
        drop(webview);
        drop(container);
        drop(window);
        pump_gtk();

        let _ = reply.send(outcome);
    }

    /// Linux desktop host backed by the standalone hidden `wry`/WebKitGTK
    /// WebView worker.
    pub struct DesktopDownloadWebViewHost {
        closed: AtomicBool,
        forced_unavailable: Option<String>,
        active: Mutex<Vec<std::sync::Weak<AtomicBool>>>,
    }

    impl Default for DesktopDownloadWebViewHost {
        fn default() -> Self {
            Self::new()
        }
    }

    impl DesktopDownloadWebViewHost {
        /// Create an available desktop WebView host. The GTK worker thread is
        /// started lazily on the first harvest.
        pub fn new() -> Self {
            Self {
                closed: AtomicBool::new(false),
                forced_unavailable: None,
                active: Mutex::new(Vec::new()),
            }
        }

        /// Create a desktop host forced into [`DownloadWebViewAvailability::Unavailable`]
        /// with `reason` (useful for diagnostics and tests).
        pub fn with_reason(reason: impl Into<String>) -> Self {
            Self {
                closed: AtomicBool::new(false),
                forced_unavailable: Some(reason.into()),
                active: Mutex::new(Vec::new()),
            }
        }

        fn register_cancel(&self, cancel: &Arc<AtomicBool>) {
            if let Ok(mut active) = self.active.lock() {
                active.retain(|weak| weak.strong_count() > 0);
                active.push(Arc::downgrade(cancel));
            }
        }

        fn cancel_active(&self) {
            if let Ok(mut active) = self.active.lock() {
                for weak in active.drain(..) {
                    if let Some(cancel) = weak.upgrade() {
                        cancel.store(true, Ordering::SeqCst);
                    }
                }
            }
        }
    }

    /// Cancels the worker-side harvest if the async caller is dropped.
    struct CancelGuard(Arc<AtomicBool>);

    impl Drop for CancelGuard {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }

    #[async_trait]
    impl DownloadWebViewHost for DesktopDownloadWebViewHost {
        fn availability(&self) -> DownloadWebViewAvailability {
            if self.closed.load(Ordering::SeqCst) {
                return DownloadWebViewAvailability::unavailable(
                    "download WebView host has been shut down",
                );
            }
            if let Some(reason) = &self.forced_unavailable {
                return DownloadWebViewAvailability::unavailable(reason.clone());
            }
            if let Some(reason) = desktop::worker_init_error() {
                return DownloadWebViewAvailability::unavailable(reason);
            }
            DownloadWebViewAvailability::Available
        }

        async fn harvest_po_token(
            &self,
            request: &DownloadWebViewRequest,
        ) -> Result<HarvestedPoToken, DownloadWebViewError> {
            if self.closed.load(Ordering::SeqCst) {
                return Err(DownloadWebViewError::ShutDown);
            }
            if let Some(reason) = &self.forced_unavailable {
                return Err(DownloadWebViewError::Unavailable(reason.clone()));
            }

            let video_id = request.resolve_video_id()?;
            let watch_url = request.watch_url()?;
            let worker = gtk_worker().map_err(DownloadWebViewError::Unavailable)?;

            let timeout = crate::infrastructure::media::po_token_harvester::DEFAULT_HARVEST_TIMEOUT;
            let cancel = Arc::new(AtomicBool::new(false));
            self.register_cancel(&cancel);
            let cancel_guard = CancelGuard(Arc::clone(&cancel));

            let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
            if worker
                .tx
                .send(DesktopCommand::Harvest(DesktopHarvestCommand {
                    video_id: video_id.clone(),
                    watch_url,
                    timeout,
                    cancel: Arc::clone(&cancel),
                    reply: reply_tx,
                }))
                .is_err()
            {
                return Err(DownloadWebViewError::HarvestFailed(
                    "desktop WebView worker is not running".to_string(),
                ));
            }

            // Outer safety timeout lets the worker enforce its own timeout,
            // destroy the WebView and reply first; only then do we give up.
            let wait_timeout = timeout + Duration::from_secs(2);
            let outcome = match tokio::time::timeout(wait_timeout, reply_rx).await {
                Ok(Ok(Ok(token))) => finalize_harvested_token(&video_id, token),
                Ok(Ok(Err(err))) => Err(err),
                Ok(Err(_)) => Err(DownloadWebViewError::HarvestFailed(
                    "desktop WebView worker dropped the harvest reply".to_string(),
                )),
                Err(_) => {
                    cancel.store(true, Ordering::SeqCst);
                    Err(DownloadWebViewError::HarvestFailed(format!(
                        "desktop WebView harvest timed out after {}s",
                        timeout.as_secs()
                    )))
                }
            };
            drop(cancel_guard);
            outcome
        }

        async fn shutdown(&self) {
            self.closed.store(true, Ordering::SeqCst);
            self.cancel_active();
        }
    }
}

#[cfg(all(target_os = "linux", feature = "desktop-webview"))]
pub use desktop::DesktopDownloadWebViewHost;

/// Android hidden WebView host backed by the existing standalone Kotlin bridge.
///
/// Delegates to [`PoTokenHarvester::harvest_via_webview`], which on Android
/// calls `PoTokenHarvesterBridge.startHarvest` over JNI and waits for the
/// `nativeSubmitHarvested` / `nativeFailHarvest` callbacks. This type does not
/// duplicate any JNI dispatch.
#[cfg(target_os = "android")]
pub struct AndroidDownloadWebViewHost {
    harvester: PoTokenHarvester,
    app: HarvesterAppContext,
    closed: AtomicBool,
}

#[cfg(target_os = "android")]
impl AndroidDownloadWebViewHost {
    /// Create an Android host using the native-ui (Tauri-free) context.
    #[cfg(not(feature = "tauri-ui"))]
    pub fn new(harvester: PoTokenHarvester) -> Self {
        Self::from_parts(harvester, ())
    }

    /// Create an Android host when the legacy `tauri-ui` feature is enabled.
    #[cfg(feature = "tauri-ui")]
    pub fn new(harvester: PoTokenHarvester, app: HarvesterAppContext) -> Self {
        Self::from_parts(harvester, app)
    }

    fn from_parts(harvester: PoTokenHarvester, app: HarvesterAppContext) -> Self {
        // JNI callbacks are delivered through the global active harvester slot.
        // Make sure it points at the harvester instance this host awaits on.
        register_active_harvester(Arc::new(harvester.clone()));
        Self {
            harvester,
            app,
            closed: AtomicBool::new(false),
        }
    }

    fn platform_availability() -> DownloadWebViewAvailability {
        let vm_ptr = crate::android_jni::INITIAL_VM.load(Ordering::SeqCst);
        if vm_ptr.is_null() {
            DownloadWebViewAvailability::unavailable(
                "Android JavaVM was not captured in JNI_OnLoad; \
                 PoTokenHarvesterBridge unavailable",
            )
        } else {
            DownloadWebViewAvailability::Available
        }
    }
}

#[cfg(target_os = "android")]
#[async_trait]
impl DownloadWebViewHost for AndroidDownloadWebViewHost {
    fn availability(&self) -> DownloadWebViewAvailability {
        if self.closed.load(Ordering::SeqCst) {
            return DownloadWebViewAvailability::unavailable(
                "download WebView host has been shut down",
            );
        }
        Self::platform_availability()
    }

    async fn harvest_po_token(
        &self,
        request: &DownloadWebViewRequest,
    ) -> Result<HarvestedPoToken, DownloadWebViewError> {
        if self.closed.load(Ordering::SeqCst) {
            return Err(DownloadWebViewError::ShutDown);
        }
        let video_id = request.resolve_video_id()?;
        if let DownloadWebViewAvailability::Unavailable(reason) = Self::platform_availability() {
            return Err(DownloadWebViewError::Unavailable(reason));
        }

        let token = self
            .harvester
            .harvest_via_webview(&self.app, &video_id)
            .await
            .map_err(DownloadWebViewError::HarvestFailed)?;
        finalize_harvested_token(&video_id, token)
    }

    async fn shutdown(&self) {
        self.closed.store(true, Ordering::SeqCst);
    }
}

/// Injectable in-memory host for unit tests and wiring checks.
pub struct MockDownloadWebViewHost {
    availability: DownloadWebViewAvailability,
    response: Result<HarvestedPoToken, DownloadWebViewError>,
    requests: Mutex<Vec<DownloadWebViewRequest>>,
    closed: AtomicBool,
}

impl MockDownloadWebViewHost {
    /// Create an available mock that returns `response` for every request.
    pub fn new(response: Result<HarvestedPoToken, DownloadWebViewError>) -> Self {
        Self {
            availability: DownloadWebViewAvailability::Available,
            response,
            requests: Mutex::new(Vec::new()),
            closed: AtomicBool::new(false),
        }
    }

    /// Create an unavailable mock that fails with [`DownloadWebViewError::Unavailable`].
    pub fn unavailable(reason: impl Into<String>) -> Self {
        let reason = reason.into();
        Self {
            availability: DownloadWebViewAvailability::unavailable(reason.clone()),
            response: Err(DownloadWebViewError::Unavailable(reason)),
            requests: Mutex::new(Vec::new()),
            closed: AtomicBool::new(false),
        }
    }

    /// Requests received by this mock so far.
    pub fn requests(&self) -> Vec<DownloadWebViewRequest> {
        self.requests
            .lock()
            .map(|guard| guard.clone())
            .unwrap_or_default()
    }

    /// Whether [`DownloadWebViewHost::shutdown`] has been called.
    pub fn is_closed(&self) -> bool {
        self.closed.load(Ordering::SeqCst)
    }
}

#[async_trait]
impl DownloadWebViewHost for MockDownloadWebViewHost {
    fn availability(&self) -> DownloadWebViewAvailability {
        if self.closed.load(Ordering::SeqCst) {
            return DownloadWebViewAvailability::unavailable(
                "download WebView host has been shut down",
            );
        }
        self.availability.clone()
    }

    async fn harvest_po_token(
        &self,
        request: &DownloadWebViewRequest,
    ) -> Result<HarvestedPoToken, DownloadWebViewError> {
        if self.closed.load(Ordering::SeqCst) {
            return Err(DownloadWebViewError::ShutDown);
        }
        if let DownloadWebViewAvailability::Unavailable(reason) = &self.availability {
            return Err(DownloadWebViewError::Unavailable(reason.clone()));
        }
        let video_id = request.resolve_video_id()?;
        if let Ok(mut guard) = self.requests.lock() {
            guard.push(request.clone());
        }
        match &self.response {
            Ok(token) => finalize_harvested_token(&video_id, token.clone()),
            Err(err) => Err(err.clone()),
        }
    }

    async fn shutdown(&self) {
        self.closed.store(true, Ordering::SeqCst);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE_ID: &str = "dQw4w9WgXcQ";

    fn token(video_id: &str, po_token: &str) -> HarvestedPoToken {
        HarvestedPoToken {
            video_id: video_id.to_string(),
            po_token: po_token.to_string(),
            visitor_data: Some("visitor_123".to_string()),
            source: "test".to_string(),
        }
    }

    fn assert_send_sync<T: Send + Sync>() {}

    #[test]
    fn host_trait_is_object_safe_and_send_sync() {
        assert_send_sync::<Arc<dyn DownloadWebViewHost>>();
        let host: Arc<dyn DownloadWebViewHost> =
            Arc::new(MockDownloadWebViewHost::new(Ok(token(SAMPLE_ID, "pot"))));
        assert!(host.is_available());
    }

    #[test]
    fn request_resolves_raw_video_id() {
        let req = DownloadWebViewRequest::for_video_id(SAMPLE_ID);
        assert_eq!(req.resolve_video_id().expect("id"), SAMPLE_ID);
        assert_eq!(req.target(), SAMPLE_ID);
        assert_eq!(
            req.watch_url().expect("watch url"),
            format!("https://www.youtube.com/watch?v={SAMPLE_ID}")
        );
    }

    #[test]
    fn request_resolves_supported_youtube_urls() {
        let cases = [
            format!("https://www.youtube.com/watch?v={SAMPLE_ID}"),
            format!("https://youtube.com/watch?v={SAMPLE_ID}&t=42s"),
            format!("https://m.youtube.com/watch?v={SAMPLE_ID}"),
            format!("https://music.youtube.com/watch?v={SAMPLE_ID}"),
            format!("https://www.youtube-nocookie.com/embed/{SAMPLE_ID}"),
            format!("https://youtu.be/{SAMPLE_ID}?si=abc"),
            format!("https://www.youtube.com/shorts/{SAMPLE_ID}"),
            format!("https://www.youtube.com/embed/{SAMPLE_ID}"),
            format!("https://www.youtube.com/live/{SAMPLE_ID}"),
            format!("www.youtube.com/watch?v={SAMPLE_ID}"),
            format!("youtu.be/{SAMPLE_ID}"),
            format!("//www.youtube.com/watch?v={SAMPLE_ID}"),
        ];
        for target in cases {
            let resolved = DownloadWebViewRequest::for_url(&target)
                .resolve_video_id()
                .unwrap_or_else(|e| panic!("{target} should resolve: {e}"));
            assert_eq!(resolved, SAMPLE_ID, "target {target}");
        }
    }

    #[test]
    fn request_rejects_invalid_targets() {
        for target in [
            "",
            "   ",
            "https://example.com/watch?v=dQw4w9WgXcQ",
            "https://www.youtube.com/watch",
            "https://www.youtube.com/watch?v=",
            "https://www.youtube.com/watch?v=bad%20id",
            "not a video id",
            "dQw4w9WgXcQ/extra",
            "https://youtu.be/",
        ] {
            let err = DownloadWebViewRequest::new(target)
                .resolve_video_id()
                .expect_err("target should be rejected");
            assert!(
                matches!(err, DownloadWebViewError::InvalidTarget(_)),
                "target {target:?} produced {err:?}"
            );
        }
    }

    #[test]
    fn watch_url_is_canonical_even_for_short_url_input() {
        let req = DownloadWebViewRequest::for_url(format!("https://youtu.be/{SAMPLE_ID}?si=x"));
        assert_eq!(
            req.watch_url().expect("watch url"),
            format!("https://www.youtube.com/watch?v={SAMPLE_ID}")
        );
    }

    #[test]
    fn finalize_rejects_empty_po_token_and_fills_missing_video_id() {
        let empty = finalize_harvested_token(SAMPLE_ID, token(SAMPLE_ID, "   "))
            .expect_err("empty token must fail");
        assert!(matches!(empty, DownloadWebViewError::HarvestFailed(_)));

        let filled = finalize_harvested_token(SAMPLE_ID, token("", "pot_ok"))
            .expect("token with missing video id");
        assert_eq!(filled.video_id, SAMPLE_ID);
        assert_eq!(filled.po_token, "pot_ok");
        assert_eq!(filled.visitor_data.as_deref(), Some("visitor_123"));
    }

    #[cfg(not(all(target_os = "linux", feature = "desktop-webview")))]
    #[test]
    fn desktop_host_is_explicitly_unavailable() {
        let host = DesktopDownloadWebViewHost::new();
        let availability = host.availability();
        assert!(!availability.is_available());
        let reason = availability.reason().expect("reason");
        assert!(reason.contains("desktop"));
        assert!(reason.contains("wry"));

        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .expect("runtime");
        let err = rt
            .block_on(host.harvest_po_token(&DownloadWebViewRequest::for_video_id(SAMPLE_ID)))
            .expect_err("desktop placeholder must not pretend to harvest");
        assert!(matches!(err, DownloadWebViewError::Unavailable(_)));

        rt.block_on(host.shutdown());
        assert!(!host.is_available());
        let err = rt
            .block_on(host.harvest_po_token(&DownloadWebViewRequest::for_video_id(SAMPLE_ID)))
            .expect_err("shutdown host rejects harvest");
        assert_eq!(err, DownloadWebViewError::ShutDown);
    }

    #[cfg(all(target_os = "linux", feature = "desktop-webview"))]
    #[test]
    fn desktop_host_is_available_and_rejects_after_shutdown() {
        let host = DesktopDownloadWebViewHost::new();
        assert_eq!(host.availability(), DownloadWebViewAvailability::Available);

        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .expect("runtime");
        let err = rt
            .block_on(host.harvest_po_token(&DownloadWebViewRequest::new("bad target")))
            .expect_err("invalid target rejected before spawning a WebView");
        assert!(matches!(err, DownloadWebViewError::InvalidTarget(_)));

        rt.block_on(host.shutdown());
        assert!(!host.is_available());
        let err = rt
            .block_on(host.harvest_po_token(&DownloadWebViewRequest::for_video_id(SAMPLE_ID)))
            .expect_err("shutdown host rejects harvest");
        assert_eq!(err, DownloadWebViewError::ShutDown);
    }

    #[cfg(all(target_os = "linux", feature = "desktop-webview"))]
    #[test]
    fn desktop_host_with_reason_is_forced_unavailable() {
        let host = DesktopDownloadWebViewHost::with_reason("diagnostic reason");
        assert_eq!(
            host.availability(),
            DownloadWebViewAvailability::unavailable("diagnostic reason")
        );
        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .expect("runtime");
        let err = rt
            .block_on(host.harvest_po_token(&DownloadWebViewRequest::for_video_id(SAMPLE_ID)))
            .expect_err("forced unavailable host refuses harvest");
        assert_eq!(
            err,
            DownloadWebViewError::Unavailable("diagnostic reason".to_string())
        );
    }

    #[cfg(all(target_os = "linux", feature = "desktop-webview"))]
    #[test]
    fn desktop_ipc_payload_parses_hook_shape_and_rejects_malformed() {
        let payload = super::desktop::parse_ipc_harvest_payload(
            r#"{"videoId":"dQw4w9WgXcQ","poToken":"pot_abc","visitorData":"vd_123","source":"webview_harvest"}"#,
        )
        .expect("hook payload parses");
        assert_eq!(payload.video_id, SAMPLE_ID);
        assert_eq!(payload.po_token, "pot_abc");
        assert_eq!(payload.visitor_data.as_deref(), Some("vd_123"));
        assert_eq!(payload.source, "webview_harvest");

        assert!(super::desktop::parse_ipc_harvest_payload("").is_err());
        assert!(super::desktop::parse_ipc_harvest_payload("   ").is_err());
        assert!(super::desktop::parse_ipc_harvest_payload("not json").is_err());
        assert!(super::desktop::parse_ipc_harvest_payload(r#"{"videoId":"x"}"#).is_err());
    }

    #[cfg(all(target_os = "linux", feature = "desktop-webview"))]
    #[test]
    fn desktop_ipc_bridge_script_targets_wry_ipc_and_hook_command() {
        let script = super::desktop::IPC_BRIDGE_SCRIPT;
        assert!(script.contains("__TAURI_INTERNALS__"));
        assert!(script.contains("record_harvested_po_token"));
        assert!(script.contains("window.ipc.postMessage"));
        assert!(script.contains("JSON.stringify(args.payload)"));
    }

    /// Manual runtime smoke test (needs a display, e.g. Wayland or Xvfb):
    /// `cargo test --lib desktop_runtime_smoke_loads_harmless_page -- --ignored --nocapture`
    #[cfg(all(target_os = "linux", feature = "desktop-webview"))]
    #[test]
    #[ignore = "requires a live GTK display session"]
    fn desktop_runtime_smoke_loads_harmless_page() {
        let url = "data:text/html,<html><body><h1>auralis-smoke</h1></body></html>";
        let result = super::desktop::smoke_load_url(url, std::time::Duration::from_secs(15));
        println!("desktop smoke load result: {result:?}");
        assert_eq!(result, Ok(true), "hidden WebView should load the page");
    }

    /// Manual runtime smoke test for loading the YouTube watch page itself:
    /// `cargo test --lib desktop_runtime_smoke_loads_youtube_watch_page -- --ignored --nocapture`
    #[cfg(all(target_os = "linux", feature = "desktop-webview"))]
    #[test]
    #[ignore = "requires a live GTK display session and network"]
    fn desktop_runtime_smoke_loads_youtube_watch_page() {
        let url = format!("https://www.youtube.com/watch?v={SAMPLE_ID}");
        let result = super::desktop::smoke_load_url(&url, std::time::Duration::from_secs(25));
        println!("desktop smoke YouTube watch page load result: {result:?}");
        assert_eq!(
            result,
            Ok(true),
            "hidden WebView should finish loading YouTube"
        );
    }

    /// Manual runtime smoke test for the full hidden YouTube harvest:
    /// `cargo test --lib desktop_runtime_smoke_youtube_harvest -- --ignored --nocapture`
    #[cfg(all(target_os = "linux", feature = "desktop-webview"))]
    #[test]
    #[ignore = "requires a live GTK display session and network"]
    fn desktop_runtime_smoke_youtube_harvest() {
        let host = DesktopDownloadWebViewHost::new();
        assert_eq!(host.availability(), DownloadWebViewAvailability::Available);
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        let started = std::time::Instant::now();
        let outcome =
            rt.block_on(host.harvest_po_token(&DownloadWebViewRequest::for_video_id(SAMPLE_ID)));
        println!(
            "desktop smoke harvest outcome after {:?}: {outcome:?}",
            started.elapsed()
        );
        // A token is a bonus; the smoke test only requires a clean result
        // (success or an explained harvest failure/timeout), never a hang.
        match outcome {
            Ok(token) => {
                assert_eq!(token.video_id, SAMPLE_ID);
                assert!(!token.po_token.is_empty());
            }
            Err(DownloadWebViewError::HarvestFailed(_)) => {}
            Err(other) => panic!("unexpected harvest error: {other:?}"),
        }
        rt.block_on(host.shutdown());
        assert!(!host.is_available());
    }

    #[test]
    fn mock_host_harvests_and_records_request() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .expect("runtime");
        let host = MockDownloadWebViewHost::new(Ok(token("", "pot_mock")));
        let req = DownloadWebViewRequest::for_url(format!("https://youtu.be/{SAMPLE_ID}"));

        let harvested = rt
            .block_on(host.harvest_po_token(&req))
            .expect("mock harvest");
        assert_eq!(harvested.video_id, SAMPLE_ID);
        assert_eq!(harvested.po_token, "pot_mock");
        assert_eq!(host.requests(), vec![req]);

        rt.block_on(host.shutdown());
        assert!(host.is_closed());
        let err = rt
            .block_on(host.harvest_po_token(&DownloadWebViewRequest::for_video_id(SAMPLE_ID)))
            .expect_err("closed mock rejects harvest");
        assert_eq!(err, DownloadWebViewError::ShutDown);
    }

    #[test]
    fn mock_host_propagates_errors_and_validates_targets() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .expect("runtime");
        let failing = MockDownloadWebViewHost::new(Err(DownloadWebViewError::HarvestFailed(
            "timeout".to_string(),
        )));
        let err = rt
            .block_on(failing.harvest_po_token(&DownloadWebViewRequest::for_video_id(SAMPLE_ID)))
            .expect_err("error propagated");
        assert_eq!(
            err,
            DownloadWebViewError::HarvestFailed("timeout".to_string())
        );

        let unavailable = MockDownloadWebViewHost::unavailable("no webview");
        assert!(!unavailable.is_available());
        let err = rt
            .block_on(unavailable.harvest_po_token(&DownloadWebViewRequest::new("bad target")))
            .expect_err("unavailable");
        // Unavailable is reported before target parsing, matching platform host
        // short-circuiting when there is no WebView to spawn.
        assert_eq!(
            err,
            DownloadWebViewError::Unavailable("no webview".to_string())
        );

        let host = MockDownloadWebViewHost::new(Ok(token(SAMPLE_ID, "pot")));
        let err = rt
            .block_on(host.harvest_po_token(&DownloadWebViewRequest::new("bad target")))
            .expect_err("invalid target");
        assert!(matches!(err, DownloadWebViewError::InvalidTarget(_)));
    }
}
