//! Tauri-free YouTube resolver and native HTTP fetch facade.
//!
//! Delegates actual resolution to the headless QuickJS-ng resolver in
//! [`crate::infrastructure::media::qjs_resolver`] and adds the PO-token
//! lookup/inject/403-retry flow shared by downloads and native callers.

use crate::application::attestation::{clear_injected_token_opts, PoTokenService};
use crate::infrastructure::media::po_token_harvester::HarvesterAppContext;
use crate::infrastructure::media::qjs_resolver::{self, ResolvedTrack};
use base64::Engine as _;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use tracing::warn;

/// Request payload for native HTTP fetch (bypasses browser CORS).
#[derive(Debug, Default, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct HttpFetchRequest {
    pub url: String,
    pub method: Option<String>,
    pub headers: Option<HashMap<String, Option<String>>>,
    pub body: Option<String>,
    pub body_base64: Option<String>,
}

/// Response payload from native HTTP fetch.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HttpFetchResponse {
    pub status: u16,
    pub status_text: String,
    pub headers: HashMap<String, String>,
    pub body: String,
    pub body_base64: Option<String>,
}

/// Whether `url` is a user-facing YouTube page link.
pub fn is_youtube_page_url(url: &str) -> bool {
    qjs_resolver::is_youtube_page_url(url)
}

/// Extract the YouTube video id from a URL, if present.
pub fn extract_youtube_video_id(url: &str) -> Option<String> {
    qjs_resolver::extract_youtube_video_id(url)
}

async fn attach_if_available(
    po_tokens: Option<&PoTokenService>,
    ctx: &HarvesterAppContext,
    url: &str,
    opts: &mut serde_json::Value,
    force_refresh: bool,
) {
    if let Some(service) = po_tokens {
        service.attach_to_opts(ctx, url, opts, force_refresh).await;
    }
}

/// Resolve a YouTube URL to a typed track, retrying once with a force-refreshed
/// PO token when the resolver reports a 403/PO-token failure.
pub async fn resolve_youtube_track_with_retry(
    po_tokens: Option<&PoTokenService>,
    ctx: &HarvesterAppContext,
    url: &str,
    opts: &mut serde_json::Value,
) -> Result<ResolvedTrack, String> {
    attach_if_available(po_tokens, ctx, url, opts, false).await;
    match qjs_resolver::resolve_youtube_url(url, opts.clone()).await {
        Ok(track) => Ok(track),
        Err(err) if qjs_resolver::is_pot_or_403_error(&err) => {
            warn!(
                url = %url,
                error = %err,
                "Resolver returned 403/PO-token error; forcing token refresh and retrying once"
            );
            clear_injected_token_opts(opts);
            attach_if_available(po_tokens, ctx, url, opts, true).await;
            qjs_resolver::resolve_youtube_url(url, opts.clone()).await
        }
        Err(err) => Err(err),
    }
}

/// Resolve a YouTube URL to raw resolver JSON, retrying once on 403/PO-token failure.
pub async fn resolve_youtube_json_with_retry(
    po_tokens: Option<&PoTokenService>,
    ctx: &HarvesterAppContext,
    url: &str,
    opts: &mut serde_json::Value,
) -> Result<serde_json::Value, String> {
    attach_if_available(po_tokens, ctx, url, opts, false).await;
    match qjs_resolver::resolve_youtube_json(url, opts.clone()).await {
        Ok(value) => Ok(value),
        Err(err) if qjs_resolver::is_pot_or_403_error(&err) => {
            warn!(
                url = %url,
                error = %err,
                "resolve_youtube_json hit 403/PO-token error; forcing token refresh and retrying once"
            );
            clear_injected_token_opts(opts);
            attach_if_available(po_tokens, ctx, url, opts, true).await;
            qjs_resolver::resolve_youtube_json(url, opts.clone()).await
        }
        Err(err) => Err(err),
    }
}

/// Resolve a user-facing YouTube URL into the raw resolver payload.
pub async fn resolve_audio_url(
    po_tokens: Option<&PoTokenService>,
    ctx: &HarvesterAppContext,
    url: &str,
    options: Option<serde_json::Value>,
) -> Result<serde_json::Value, String> {
    if !is_youtube_page_url(url) {
        return Err("Only YouTube URLs are supported by resolve_audio_url".to_string());
    }
    let mut opts = options.unwrap_or_else(|| serde_json::json!({}));
    resolve_youtube_json_with_retry(po_tokens, ctx, url, &mut opts).await
}

/// Resolve a YouTube URL into a typed [`ResolvedTrack`].
pub async fn resolve_youtube_track(
    po_tokens: Option<&PoTokenService>,
    ctx: &HarvesterAppContext,
    url: &str,
    options: Option<serde_json::Value>,
) -> Result<ResolvedTrack, String> {
    if !is_youtube_page_url(url) {
        return Err("Only YouTube URLs are supported for resolution".to_string());
    }
    let mut opts = options.unwrap_or_else(|| serde_json::json!({}));
    resolve_youtube_track_with_retry(po_tokens, ctx, url, &mut opts).await
}

/// Resolve a YouTube URL without attaching a PO token or needing a UI harvest
/// context (used by Tauri-free callers on builds where the legacy `tauri-ui`
/// feature changes [`HarvesterAppContext`]).
pub async fn resolve_youtube_track_without_po_tokens(
    url: &str,
    options: &serde_json::Value,
) -> Result<ResolvedTrack, String> {
    if !is_youtube_page_url(url) {
        return Err("Only YouTube URLs are supported for resolution".to_string());
    }
    qjs_resolver::resolve_youtube_url(url, options.clone()).await
}

/// Search YouTube headlessly.
pub async fn search_youtube(
    query: &str,
    options: Option<serde_json::Value>,
) -> Result<serde_json::Value, String> {
    qjs_resolver::search_youtube(query, options.unwrap_or_else(|| serde_json::json!({}))).await
}

/// Search YouTube (alias matching the legacy command name).
pub async fn search_audio(
    query: &str,
    options: Option<serde_json::Value>,
) -> Result<serde_json::Value, String> {
    search_youtube(query, options).await
}

/// Expand a YouTube playlist URL or id headlessly.
pub async fn get_youtube_playlist(
    url_or_id: &str,
    options: Option<serde_json::Value>,
) -> Result<serde_json::Value, String> {
    qjs_resolver::get_youtube_playlist(url_or_id, options.unwrap_or_else(|| serde_json::json!({})))
        .await
}

/// HTTPS-only, allowlisted native fetch for InnerTube / YouTube endpoints.
pub async fn http_fetch(request: HttpFetchRequest) -> Result<HttpFetchResponse, String> {
    let url = reqwest::Url::parse(&request.url)
        .map_err(|e| format!("Invalid URL '{}': {e}", request.url))?;
    if url.scheme() != "https" {
        return Err("Only HTTPS URLs are permitted for native fetch".to_string());
    }
    let host = url.host_str().unwrap_or_default();
    if host.is_empty() {
        return Err("URL has no host".to_string());
    }
    if !qjs_resolver::host_is_allowed_egress(host) {
        return Err(format!(
            "Host '{host}' is not on the native fetch allowlist"
        ));
    }
    qjs_resolver::ensure_not_private_ip_host(host)?;

    let client = qjs_resolver::shared_http_client()?;
    let method = match request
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

    let mut builder = client.request(method, &request.url);
    if let Some(headers) = request.headers {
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
    if let Some(b64) = request.body_base64.as_deref() {
        if !b64.is_empty() {
            let bytes = base64::engine::general_purpose::STANDARD
                .decode(b64)
                .map_err(|e| format!("Invalid body_base64: {e}"))?;
            builder = builder.body(bytes);
        }
    } else if let Some(body) = request.body {
        builder = builder.body(body);
    }

    let response = builder
        .send()
        .await
        .map_err(|e| format!("HTTP request to {} failed: {e}", request.url))?;

    let status = response.status().as_u16();
    let status_text = response
        .status()
        .canonical_reason()
        .unwrap_or("")
        .to_string();

    let mut headers = HashMap::new();
    for (k, v) in response.headers() {
        if k.as_str().eq_ignore_ascii_case("content-encoding")
            || k.as_str().eq_ignore_ascii_case("content-length")
        {
            continue;
        }
        if let Ok(v_str) = v.to_str() {
            headers.insert(k.as_str().to_string(), v_str.to_string());
        }
    }

    let bytes = response
        .bytes()
        .await
        .map_err(|e| format!("Failed reading response body: {e}"))?;
    let body = String::from_utf8_lossy(&bytes).into_owned();
    let body_base64 = base64::engine::general_purpose::STANDARD.encode(&bytes);

    Ok(HttpFetchResponse {
        status,
        status_text,
        headers,
        body,
        body_base64: Some(body_base64),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn youtube_url_detection_and_video_id() {
        assert!(is_youtube_page_url(
            "https://www.youtube.com/watch?v=dQw4w9WgXcQ"
        ));
        assert!(is_youtube_page_url("https://youtu.be/dQw4w9WgXcQ"));
        assert!(!is_youtube_page_url(
            "https://example.com/watch?v=dQw4w9WgXcQ"
        ));
        assert_eq!(
            extract_youtube_video_id("https://youtu.be/dQw4w9WgXcQ"),
            Some("dQw4w9WgXcQ".to_string())
        );
        assert_eq!(
            extract_youtube_video_id("https://www.youtube.com/shorts/abc123"),
            Some("abc123".to_string())
        );
        assert_eq!(extract_youtube_video_id("https://example.com"), None);
    }

    #[cfg(not(feature = "tauri-ui"))]
    #[tokio::test]
    async fn resolve_audio_url_rejects_non_youtube_urls() {
        let err = resolve_audio_url(None, &(), "https://example.com/audio", None)
            .await
            .unwrap_err();
        assert!(err.contains("Only YouTube URLs"));
    }

    #[tokio::test]
    async fn http_fetch_rejects_plain_http_and_non_allowlisted_hosts() {
        let err = http_fetch(HttpFetchRequest {
            url: "http://www.youtube.com/watch".to_string(),
            ..Default::default()
        })
        .await
        .unwrap_err();
        assert!(err.contains("Only HTTPS"));

        let err = http_fetch(HttpFetchRequest {
            url: "https://example.com/".to_string(),
            ..Default::default()
        })
        .await
        .unwrap_err();
        assert!(err.contains("allowlist"));
    }
}
