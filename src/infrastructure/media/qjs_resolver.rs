//! Headless QuickJS-ng YouTube Resolver & Shared Egress Guard
//!
//! Runs Auralis's existing `ui/js/youtube.js` resolver inside an embedded
//! QuickJS-ng runtime off Tokio worker threads (`spawn_blocking`), backed by a
//! single shared connection-pooled `reqwest::Client` with strict HTTPS + SSRF
//! egress guards.

#[cfg(feature = "quickjs-resolver")]
use base64::Engine as _;
use reqwest::Client;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::OnceLock;
use std::time::Duration;

/// Exact-match hosts permitted for native HTTP fetch and resolver egress.
#[allow(dead_code)]
const HTTP_FETCH_ALLOWED_HOSTS: &[&str] = &[
    "www.youtube.com",
    "music.youtube.com",
    "youtubei.googleapis.com",
    "i.ytimg.com",
    "jnn-pa.googleapis.com",
    "www.google.com",
];

/// Subdomain-suffix hosts (`<anything>.suffix`) permitted for egress.
#[allow(dead_code)]
const HTTP_FETCH_ALLOWED_SUFFIXES: &[&str] = &[
    "googlevideo.com",
    "ytimg.com",
    "youtube.com",
    "google.com",
    "googleapis.com",
];

/// Check whether `host` is on the native-fetch egress allowlist
/// (dot-boundary suffix match; case-insensitive; trailing dot tolerated).
#[allow(dead_code)]
pub(crate) fn host_is_allowed_egress(host: &str) -> bool {
    let host = host.trim().trim_end_matches('.').to_ascii_lowercase();
    if HTTP_FETCH_ALLOWED_HOSTS.contains(&host.as_str()) {
        return true;
    }
    HTTP_FETCH_ALLOWED_SUFFIXES.iter().any(|suffix| {
        host.len() > suffix.len()
            && host.ends_with(suffix)
            && host.as_bytes()[host.len() - suffix.len() - 1] == b'.'
    })
}

/// Reject hosts that are literal private/loopback/link-local IP addresses
/// (cloud metadata endpoints, internal services, localhost).
#[allow(dead_code)]
pub(crate) fn ensure_not_private_ip_host(host: &str) -> Result<(), String> {
    use std::net::IpAddr;

    let is_private_v4 = |ip: std::net::Ipv4Addr| {
        ip.is_loopback()
            || ip.is_private()
            || ip.is_link_local()
            || ip.is_unspecified()
            || ip.is_broadcast()
    };

    let stripped = host.trim().trim_start_matches('[').trim_end_matches(']');
    let Ok(ip) = stripped.parse::<IpAddr>() else {
        return Ok(()); // regular hostname — allowlist above governs it
    };

    let blocked = match ip {
        IpAddr::V4(v4) => is_private_v4(v4),
        IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                is_private_v4(v4)
            } else {
                let seg = v6.segments();
                v6.is_loopback()
                    || v6.is_unspecified()
                    || (seg[0] & 0xfe00) == 0xfc00 // fc00::/7 unique local
                    || (seg[0] & 0xffc0) == 0xfe80 // fe80::/10 link local
            }
        }
    };

    if blocked {
        Err(format!(
            "Blocked request to private/reserved address '{host}'"
        ))
    } else {
        Ok(())
    }
}

/// Shared connection-pooled async HTTP client used by both `http_fetch` and
/// the headless QuickJS-ng resolver.
#[allow(dead_code)]
pub(crate) fn shared_http_client() -> Result<&'static Client, String> {
    static CLIENT: OnceLock<Result<Client, String>> = OnceLock::new();
    CLIENT
        .get_or_init(|| {
            let mut builder = Client::builder()
                .use_rustls_tls()
                .user_agent("Mozilla/5.0 (Linux; Android 14; Pixel 8 Build/UD1A.230803.041) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/124.0.0.0 Mobile Safari/537.36")
                .timeout(Duration::from_secs(30));
            if let Ok(pem_path) = std::env::var("SSL_CERT_FILE") {
                if let Ok(pem) = std::fs::read(&pem_path) {
                    if let Ok(cert) = reqwest::Certificate::from_pem(&pem) {
                        builder = builder.add_root_certificate(cert);
                    }
                }
            }
            builder
                .build()
                .map_err(|e| format!("Failed to create shared HTTP client: {e}"))
        })
        .as_ref()
        .map_err(|e| e.clone())
}

/// Returns `true` when `url` is a user-facing YouTube page link that should be
/// resolved into a direct audio stream URL (as opposed to an already-resolved
/// `googlevideo.com` media stream URL).
pub fn is_youtube_page_url(url: &str) -> bool {
    let Ok(parsed) = reqwest::Url::parse(url) else {
        return false;
    };
    let host = parsed
        .host_str()
        .unwrap_or_default()
        .trim_end_matches('.')
        .to_ascii_lowercase();
    matches!(
        host.as_str(),
        "youtube.com" | "www.youtube.com" | "m.youtube.com" | "music.youtube.com" | "youtu.be"
    )
}

/// Extract the YouTube video ID from common watch/short/youtu.be URLs.
pub fn extract_youtube_video_id(url: &str) -> Option<String> {
    let parsed = reqwest::Url::parse(url).ok()?;
    let host = parsed
        .host_str()
        .unwrap_or_default()
        .trim_end_matches('.')
        .to_ascii_lowercase();

    if host == "youtu.be" {
        let id = parsed.path().trim_matches('/').split('/').next()?;
        return (!id.is_empty()).then(|| id.to_string());
    }

    if let Some((_, v)) = parsed.query_pairs().find(|(k, _)| k == "v") {
        let id = v.trim();
        if !id.is_empty() {
            return Some(id.to_string());
        }
    }

    let mut segments = parsed.path_segments()?;
    match segments.next()? {
        "shorts" | "embed" | "live" => {
            let id = segments.next()?.trim();
            (!id.is_empty()).then(|| id.to_string())
        }
        _ => None,
    }
}

/// Inject cached/harvested PO token and visitor data into QuickJS-ng resolver
/// options (`ui/js/youtube.js` accepts both camelCase and snake_case keys).
///
/// Existing caller-supplied `poToken`/`po_token` values are preserved.
pub fn inject_po_token_opts(opts: &mut serde_json::Value, po_token: &str, visitor_data: &str) {
    if !opts.is_object() {
        *opts = serde_json::json!({});
    }
    let Some(map) = opts.as_object_mut() else {
        return;
    };

    let has_token = map
        .get("poToken")
        .or_else(|| map.get("po_token"))
        .and_then(|v| v.as_str())
        .is_some_and(|s| !s.trim().is_empty());

    if !has_token && !po_token.trim().is_empty() {
        map.insert(
            "poToken".to_string(),
            serde_json::Value::String(po_token.trim().to_string()),
        );
        map.insert(
            "po_token".to_string(),
            serde_json::Value::String(po_token.trim().to_string()),
        );
    }

    let has_visitor = map
        .get("visitorData")
        .or_else(|| map.get("visitor_data"))
        .and_then(|v| v.as_str())
        .is_some_and(|s| !s.trim().is_empty());

    if !has_visitor && !visitor_data.trim().is_empty() {
        map.insert(
            "visitorData".to_string(),
            serde_json::Value::String(visitor_data.trim().to_string()),
        );
        map.insert(
            "visitor_data".to_string(),
            serde_json::Value::String(visitor_data.trim().to_string()),
        );
    }
}

/// Heuristic check for YouTube HTTP 403 or PO-token/BotGuard rejection errors
/// that warrant a single cache invalidation + forced WebView re-harvest retry.
pub fn is_pot_or_403_error(err: &str) -> bool {
    let lower = err.to_ascii_lowercase();
    lower.contains("403")
        || lower.contains("po_token")
        || lower.contains("potoken")
        || lower.contains("botguard")
        || lower.contains("login_required")
}

/// Resolved audio track metadata returned by the headless QuickJS-ng resolver.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ResolvedTrack {
    #[serde(default)]
    pub kind: Option<String>,
    pub stream_url: String,
    pub title: String,
    #[serde(default)]
    pub artist: Option<String>,
    #[serde(default)]
    pub author: Option<String>,
    #[serde(default)]
    pub album: Option<String>,
    #[serde(default)]
    pub platform: Option<String>,
    #[serde(default)]
    pub ext: Option<String>,
    #[serde(default)]
    pub total_bytes: Option<u64>,
    #[serde(default)]
    pub thumbnail: Option<String>,
    #[serde(default)]
    pub headers: Option<HashMap<String, String>>,
    #[serde(default)]
    pub expected_duration_secs: Option<u32>,
    #[serde(default)]
    pub duration: Option<u32>,
    #[serde(default)]
    pub duration_secs: Option<u32>,
    #[serde(default)]
    pub client: Option<String>,
    /// Opaque SABR config from the JS resolver (kind == "sabr"). `None` for
    /// the regular HTTP path.
    #[serde(default)]
    pub sabr: Option<serde_json::Value>,
}

/// Resolve a YouTube page URL into a direct audio stream payload using the
/// embedded QuickJS-ng runtime (enabled with `--features quickjs-resolver`).
#[cfg(feature = "quickjs-resolver")]
pub async fn resolve_youtube_url(
    url: &str,
    opts: serde_json::Value,
) -> Result<ResolvedTrack, String> {
    let raw = resolve_youtube_json(url, opts).await?;
    let kind = raw.get("kind").and_then(|v| v.as_str());
    if let Some(k) = kind {
        if k != "track" && k != "sabr" {
            return Err(format!("Resolved URL is not a single track (kind={})", k));
        }
    }

    let is_sabr = matches!(kind, Some("sabr"));
    // A SABR payload has no direct stream URL: the transfer is driven by
    // the opaque `sabr` config. The downloader's http(s) URL check is
    // bypassed when `sabr` is set.
    let mut raw = raw;
    if is_sabr && raw.get("stream_url").is_none() {
        raw["stream_url"] = serde_json::json!("sabr://sabr");
    }
    let mut track = serde_json::from_value::<ResolvedTrack>(raw)
        .map_err(|e| format!("Failed to deserialize resolved track: {e}"))?;
    if track.artist.is_none() {
        track.artist = track.author.clone();
    }
    if track.expected_duration_secs.is_none() {
        track.expected_duration_secs = track.duration_secs.or(track.duration);
    }
    Ok(track)
}

/// Resolve a YouTube page URL and return the raw JSON value emitted by
/// `AuralisYouTube.resolve(url, opts)`.
#[cfg(feature = "quickjs-resolver")]
pub async fn resolve_youtube_json(
    url: &str,
    opts: serde_json::Value,
) -> Result<serde_json::Value, String> {
    call_youtube_resolver(serde_json::json!({
        "action": "resolve",
        "url": url,
        "opts": opts,
    }))
    .await
}

/// Search YouTube via `AuralisYouTube.search(query, opts)` inside QuickJS-ng.
#[cfg(feature = "quickjs-resolver")]
pub async fn search_youtube(
    query: &str,
    opts: serde_json::Value,
) -> Result<serde_json::Value, String> {
    let q = query.trim();
    if q.is_empty() {
        return Ok(serde_json::json!([]));
    }
    call_youtube_resolver(serde_json::json!({
        "action": "search",
        "query": q,
        "opts": opts,
    }))
    .await
}

/// Expand a YouTube playlist URL or ID via `AuralisYouTube.getPlaylist(url, opts)`
/// inside QuickJS-ng.
#[cfg(feature = "quickjs-resolver")]
pub async fn get_youtube_playlist(
    playlist_id_or_url: &str,
    opts: serde_json::Value,
) -> Result<serde_json::Value, String> {
    let target = playlist_id_or_url.trim();
    if target.is_empty() {
        return Err("Playlist URL or ID must not be empty".to_string());
    }
    call_youtube_resolver(serde_json::json!({
        "action": "playlist",
        "url": target,
        "opts": opts,
    }))
    .await
}

/// Run the JS-side SABR audio download (`sabr_download.js`) via the QuickJS
/// entry's `sabr` action. Returns the JSON value
/// `{ chunks_base64: [...], bytes, audio_itag, client }`.
#[cfg(feature = "quickjs-resolver")]
pub async fn run_sabr_download(cfg: serde_json::Value) -> Result<serde_json::Value, String> {
    call_youtube_resolver(serde_json::json!({
        "action": "sabr",
        "sabr": cfg,
    }))
    .await
}

#[cfg(not(feature = "quickjs-resolver"))]
pub async fn run_sabr_download(_cfg: serde_json::Value) -> Result<serde_json::Value, String> {
    Err("SABR downloads require the quickjs-resolver feature".to_string())
}

#[cfg(feature = "quickjs-resolver")]
async fn call_youtube_resolver(input: serde_json::Value) -> Result<serde_json::Value, String> {
    use std::ffi::{c_void, CStr, CString};
    use std::os::raw::{c_char, c_int};

    const POLYFILL_SRC: &str = include_str!("qjs_polyfill.mjs");
    const ENTRY_SRC: &str = r#"import './youtube.js';
(async () => {
  try {
    const input = JSON.parse(globalThis.__auralis_resolver_input);
    const action = input.action || 'resolve';
    const opts = input.opts || {};
    let result;
    if (action === 'search') {
      result = await globalThis.AuralisYouTube.search(input.query || '', opts);
    } else if (action === 'playlist') {
      result = await globalThis.AuralisYouTube.getPlaylist(input.url || '', opts);
    } else if (action === 'sabr') {
      const sabrMod = await import('./sabr_download.js');
      result = await sabrMod.downloadSabrAudio(input.sabr || {});
    } else {
      result = await globalThis.AuralisYouTube.resolve(input.url || '', opts);
    }
    globalThis.__rust_set_result(JSON.stringify({ ok: true, value: result }));
  } catch (e) {
    const errPayload = {
      message: String(e && e.message ? e.message : e),
    };
    if (e && typeof e === 'object') {
      for (const k of ['client_report', 'client_report_text', 'mint_report', 'mint_report_text', 'mint_state']) {
        if (e[k] !== undefined) errPayload[k] = e[k];
      }
    }
    globalThis.__rust_set_result(JSON.stringify({ ok: false, error: errPayload }));
  }
})();
"#;

    type HttpCb = extern "C" fn(
        user_data: *mut c_void,
        req_json: *const c_char,
        out_buf: *mut *mut c_char,
        out_len: *mut usize,
    ) -> c_int;
    type ResultCb = extern "C" fn(user_data: *mut c_void, json: *const c_char, len: usize);

    extern "C" {
        fn auralis_js_eval_resolver(
            polyfill_src: *const c_char,
            polyfill_len: usize,
            entry_src: *const c_char,
            entry_len: usize,
            entry_name: *const c_char,
            input_json: *const c_char,
            http_cb: HttpCb,
            result_cb: ResultCb,
            user_data: *mut c_void,
        ) -> c_int;
        fn malloc(size: usize) -> *mut c_void;
    }

    #[derive(Deserialize)]
    struct BridgeFetchReq {
        url: String,
        #[serde(default)]
        method: Option<String>,
        #[serde(default)]
        headers: Option<HashMap<String, Option<String>>>,
        #[serde(default)]
        body: Option<String>,
        #[serde(default)]
        body_base64: Option<String>,
    }

    #[derive(Serialize)]
    struct BridgeFetchResp {
        ok: bool,
        status: u16,
        status_text: String,
        headers: HashMap<String, String>,
        body: String,
        body_base64: Option<String>,
    }

    struct CallContext {
        handle: tokio::runtime::Handle,
        client: Client,
        result: Option<String>,
    }

    fn write_malloc_str(s: &str, out_buf: *mut *mut c_char, out_len: *mut usize) {
        let bytes = s.as_bytes();
        unsafe {
            let ptr = malloc(bytes.len()) as *mut u8;
            if !ptr.is_null() {
                std::ptr::copy_nonoverlapping(bytes.as_ptr(), ptr, bytes.len());
                *out_buf = ptr as *mut c_char;
                *out_len = bytes.len();
            }
        }
    }

    async fn do_fetch(client: &Client, req: BridgeFetchReq) -> Result<BridgeFetchResp, String> {
        let parsed =
            reqwest::Url::parse(&req.url).map_err(|e| format!("Invalid URL '{}': {e}", req.url))?;
        if parsed.scheme() != "https" {
            return Err(format!(
                "Only HTTPS URLs are permitted (got '{}')",
                parsed.scheme()
            ));
        }
        let host = parsed.host_str().unwrap_or_default();
        if host.is_empty() {
            return Err("URL has no host".to_string());
        }
        if !host_is_allowed_egress(host) {
            return Err(format!(
                "Host '{host}' is not on the native fetch allowlist"
            ));
        }
        ensure_not_private_ip_host(host)?;

        let method = match req
            .method
            .as_deref()
            .unwrap_or("GET")
            .to_uppercase()
            .as_str()
        {
            "POST" => reqwest::Method::POST,
            "PUT" => reqwest::Method::PUT,
            "DELETE" => reqwest::Method::DELETE,
            "HEAD" => reqwest::Method::HEAD,
            "OPTIONS" => reqwest::Method::OPTIONS,
            _ => reqwest::Method::GET,
        };

        let mut builder = client.request(method, parsed);
        if let Some(headers) = req.headers {
            for (k, v) in headers {
                if k.eq_ignore_ascii_case("accept-encoding") || k.eq_ignore_ascii_case("host") {
                    continue;
                }
                if let Some(v_str) = v {
                    if let (Ok(name), Ok(val)) = (
                        reqwest::header::HeaderName::from_bytes(k.as_bytes()),
                        reqwest::header::HeaderValue::from_str(&v_str),
                    ) {
                        builder = builder.header(name, val);
                    }
                }
            }
        }
        let body_bytes: Option<Vec<u8>> = if let Some(b64) = req.body_base64.as_deref() {
            if !b64.is_empty() {
                Some(
                    base64::engine::general_purpose::STANDARD
                        .decode(b64)
                        .map_err(|e| format!("Invalid body_base64: {e}"))?,
                )
            } else {
                None
            }
        } else {
            req.body.as_deref().map(|b| b.as_bytes().to_vec())
        };
        if let Some(bytes) = body_bytes {
            if !bytes.is_empty() {
                builder = builder.body(bytes);
            }
        }

        let resp = builder
            .send()
            .await
            .map_err(|e| format!("HTTP request failed: {e}"))?;
        let status = resp.status();
        let mut resp_headers = HashMap::new();
        for (k, v) in resp.headers() {
            if k.as_str().eq_ignore_ascii_case("content-encoding")
                || k.as_str().eq_ignore_ascii_case("content-length")
            {
                continue;
            }
            if let Ok(val) = v.to_str() {
                resp_headers.insert(k.to_string(), val.to_string());
            }
        }
        let bytes = resp
            .bytes()
            .await
            .map_err(|e| format!("Failed reading response body: {e}"))?;
        let body = String::from_utf8_lossy(&bytes).into_owned();
        let body_base64 = base64::engine::general_purpose::STANDARD.encode(&bytes);

        Ok(BridgeFetchResp {
            ok: true,
            status: status.as_u16(),
            status_text: status.canonical_reason().unwrap_or("").to_string(),
            headers: resp_headers,
            body,
            body_base64: Some(body_base64),
        })
    }

    extern "C" fn http_cb(
        user_data: *mut c_void,
        req_json: *const c_char,
        out_buf: *mut *mut c_char,
        out_len: *mut usize,
    ) -> c_int {
        let ctx = unsafe { &mut *(user_data as *mut CallContext) };
        let raw = unsafe { CStr::from_ptr(req_json) }.to_string_lossy();
        let req: BridgeFetchReq = match serde_json::from_str(&raw) {
            Ok(r) => r,
            Err(e) => {
                let err = serde_json::json!({ "ok": false, "error": format!("Invalid request JSON: {e}") });
                write_malloc_str(&err.to_string(), out_buf, out_len);
                return 0;
            }
        };
        match ctx.handle.block_on(do_fetch(&ctx.client, req)) {
            Ok(resp) => {
                let json = serde_json::to_string(&resp).unwrap_or_else(|_| "{}".to_string());
                write_malloc_str(&json, out_buf, out_len);
                0
            }
            Err(e) => {
                let err = serde_json::json!({ "ok": false, "error": e });
                write_malloc_str(&err.to_string(), out_buf, out_len);
                0
            }
        }
    }

    extern "C" fn result_cb(user_data: *mut c_void, json: *const c_char, len: usize) {
        let ctx = unsafe { &mut *(user_data as *mut CallContext) };
        if !json.is_null() && len > 0 {
            let slice = unsafe { std::slice::from_raw_parts(json as *const u8, len) };
            ctx.result = Some(String::from_utf8_lossy(slice).into_owned());
        }
    }

    let client = shared_http_client()?.clone();
    let handle = tokio::runtime::Handle::current();
    let input_json = input.to_string();

    // Locate `ui/js/youtube.js` relative to repo root (or AURALIS_JS_ROOT override).
    let js_root = std::env::var("AURALIS_JS_ROOT")
        .unwrap_or_else(|_| format!("{}/ui/js", env!("CARGO_MANIFEST_DIR")));
    let entry_path = format!("{js_root}/__auralis_resolver_entry.mjs");

    let (rc, result_str) = tokio::task::spawn_blocking(move || {
        let mut ctx = CallContext {
            handle,
            client,
            result: None,
        };
        let c_entry_name = CString::new(entry_path).expect("valid entry path");
        let c_input = CString::new(input_json).expect("valid input JSON");
        let rc = unsafe {
            auralis_js_eval_resolver(
                POLYFILL_SRC.as_ptr() as *const c_char,
                POLYFILL_SRC.len(),
                ENTRY_SRC.as_ptr() as *const c_char,
                ENTRY_SRC.len(),
                c_entry_name.as_ptr(),
                c_input.as_ptr(),
                http_cb,
                result_cb,
                &mut ctx as *mut CallContext as *mut c_void,
            )
        };
        (rc, ctx.result)
    })
    .await
    .map_err(|e| format!("QuickJS resolver task panicked: {e}"))?;

    let raw = result_str
        .ok_or_else(|| format!("QuickJS resolver exited with code {rc} and no output"))?;
    let envelope: serde_json::Value = serde_json::from_str(&raw)
        .map_err(|e| format!("QuickJS resolver error (rc={rc}): {raw} ({e})"))?;
    if envelope.get("ok").and_then(|v| v.as_bool()) == Some(true) {
        Ok(envelope
            .get("value")
            .cloned()
            .unwrap_or(serde_json::Value::Null))
    } else {
        match envelope.get("error") {
            Some(serde_json::Value::Object(map)) => {
                let has_diag = [
                    "client_report",
                    "client_report_text",
                    "mint_report",
                    "mint_report_text",
                    "mint_state",
                ]
                .iter()
                .any(|k| map.contains_key(*k));
                if has_diag {
                    Err(serde_json::Value::Object(map.clone()).to_string())
                } else {
                    let msg = map
                        .get("message")
                        .and_then(|v| v.as_str())
                        .unwrap_or("Unknown resolver error");
                    Err(msg.to_string())
                }
            }
            Some(serde_json::Value::String(s)) => Err(s.clone()),
            _ => Err("Unknown resolver error".to_string()),
        }
    }
}

#[cfg(not(feature = "quickjs-resolver"))]
pub async fn resolve_youtube_url(
    _url: &str,
    _opts: serde_json::Value,
) -> Result<ResolvedTrack, String> {
    Err("QuickJS-ng resolver is not enabled in this build (compile with --features quickjs-resolver)".to_string())
}

#[cfg(not(feature = "quickjs-resolver"))]
pub async fn resolve_youtube_json(
    _url: &str,
    _opts: serde_json::Value,
) -> Result<serde_json::Value, String> {
    Err("QuickJS-ng resolver is not enabled in this build (compile with --features quickjs-resolver)".to_string())
}

#[cfg(not(feature = "quickjs-resolver"))]
pub async fn search_youtube(
    _query: &str,
    _opts: serde_json::Value,
) -> Result<serde_json::Value, String> {
    Err("QuickJS-ng resolver is not enabled in this build (compile with --features quickjs-resolver)".to_string())
}

#[cfg(not(feature = "quickjs-resolver"))]
pub async fn get_youtube_playlist(
    _playlist_id_or_url: &str,
    _opts: serde_json::Value,
) -> Result<serde_json::Value, String> {
    Err("QuickJS-ng resolver is not enabled in this build (compile with --features quickjs-resolver)".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolved_track_deserializes_sabr_payload() {
        let raw = serde_json::json!({
            "kind": "sabr",
            "stream_url": "sabr://sabr",
            "title": "Sabr Track",
            "sabr": { "server_abr_streaming_url": "https://rr---sn.example.com/abr", "audio_itag": 140 }
        });
        let track: ResolvedTrack = serde_json::from_value(raw).unwrap();
        assert_eq!(track.stream_url, "sabr://sabr");
        assert!(track.sabr.is_some());
        let cfg = track.sabr.as_ref().unwrap().as_object().unwrap();
        assert_eq!(
            cfg["server_abr_streaming_url"],
            "https://rr---sn.example.com/abr"
        );
    }

    #[test]
    fn allowlist_accepts_youtube_and_rejects_spoofs() {
        assert!(host_is_allowed_egress("www.youtube.com"));
        assert!(host_is_allowed_egress("WWW.YOUTUBE.COM."));
        assert!(host_is_allowed_egress("rr3---sn-abc.googlevideo.com"));
        assert!(host_is_allowed_egress("youtubei.googleapis.com"));
        assert!(!host_is_allowed_egress("evil-youtube.com"));
        assert!(!host_is_allowed_egress("youtube.com.evil.org"));
        assert!(!host_is_allowed_egress("example.com"));
    }

    #[test]
    fn private_ip_guard_blocks_reserved_addresses() {
        assert!(ensure_not_private_ip_host("127.0.0.1").is_err());
        assert!(ensure_not_private_ip_host("10.0.0.1").is_err());
        assert!(ensure_not_private_ip_host("169.254.169.254").is_err());
        assert!(ensure_not_private_ip_host("[::1]").is_err());
        assert!(ensure_not_private_ip_host("[::ffff:127.0.0.1]").is_err());
        assert!(ensure_not_private_ip_host("www.youtube.com").is_ok());
    }

    #[test]
    fn youtube_page_url_detection_excludes_googlevideo_streams() {
        assert!(is_youtube_page_url(
            "https://www.youtube.com/watch?v=jNQXAC9IVRw"
        ));
        assert!(is_youtube_page_url(
            "https://music.youtube.com/watch?v=jNQXAC9IVRw"
        ));
        assert!(is_youtube_page_url("https://youtu.be/jNQXAC9IVRw"));
        assert!(!is_youtube_page_url(
            "https://rr2---sn-2op5q5-5f.googlevideo.com/videoplayback?itag=140"
        ));
        assert!(!is_youtube_page_url("https://example.com/audio.mp3"));
    }

    #[test]
    fn extracts_video_id_from_supported_youtube_urls() {
        assert_eq!(
            extract_youtube_video_id("https://www.youtube.com/watch?v=jNQXAC9IVRw").as_deref(),
            Some("jNQXAC9IVRw")
        );
        assert_eq!(
            extract_youtube_video_id("https://music.youtube.com/watch?v=abc123&list=PL1")
                .as_deref(),
            Some("abc123")
        );
        assert_eq!(
            extract_youtube_video_id("https://youtu.be/shortId").as_deref(),
            Some("shortId")
        );
        assert_eq!(
            extract_youtube_video_id("https://www.youtube.com/shorts/vidShorts").as_deref(),
            Some("vidShorts")
        );
        assert!(extract_youtube_video_id("https://example.com/watch?v=nope").is_some());
    }

    #[test]
    fn inject_po_token_opts_sets_both_cases_without_overriding_caller() {
        let mut opts = serde_json::json!({ "container": "auto" });
        inject_po_token_opts(&mut opts, "tok_cached", "vis_cached");
        assert_eq!(opts["poToken"], "tok_cached");
        assert_eq!(opts["po_token"], "tok_cached");
        assert_eq!(opts["visitorData"], "vis_cached");
        assert_eq!(opts["visitor_data"], "vis_cached");

        let mut explicit =
            serde_json::json!({ "poToken": "caller_tok", "visitorData": "caller_vis" });
        inject_po_token_opts(&mut explicit, "tok_cached", "vis_cached");
        assert_eq!(explicit["poToken"], "caller_tok");
        assert_eq!(explicit["visitorData"], "caller_vis");
    }

    #[test]
    fn detects_pot_and_403_errors() {
        assert!(is_pot_or_403_error("HTTP 403 Forbidden"));
        assert!(is_pot_or_403_error("Missing po_token for client WEB"));
        assert!(is_pot_or_403_error("BotGuard attestation failed"));
        assert!(is_pot_or_403_error("LOGIN_REQUIRED"));
        assert!(!is_pot_or_403_error("DNS lookup failed"));
    }
}
