//! Download Commands
//!
//! Tauri command handlers for media downloads. The frontend resolves a
//! user-facing URL (e.g. YouTube) into a direct audio stream URL via
//! `youtube.js`; these commands stream that URL to disk through the
//! [`Downloader`].

use crate::domain::models::{AudioFormat, DownloadProgress, DownloadStatus};
use crate::infrastructure::media::downloader::{Downloader, StreamDownload};
use crate::infrastructure::media::po_token_cache::PoTokenCache;
use crate::infrastructure::media::po_token_harvester::PoTokenHarvester;
use crate::infrastructure::media::qjs_resolver;
use crate::infrastructure::media::StreamProxy;
use base64::Engine as _;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use tauri::{AppHandle, Emitter, Manager, State};
use tracing::{error, info, warn};
use uuid::Uuid;

/// A single resolved download request.
///
/// The `url` is a *direct* audio stream URL (already resolved by the frontend
/// `youtube.js` resolver), not a raw user-facing link.
#[derive(Debug, Serialize, Deserialize)]
pub struct DownloadRequest {
    /// Resolved direct audio stream URL (https).
    pub url: String,
    /// Display title.
    pub title: String,
    /// Optional artist, written into the downloaded file's tags so the library
    /// scanner does not report `Unknown Artist`.
    #[serde(default)]
    pub artist: Option<String>,
    /// Optional album, written into the downloaded file's tags.
    #[serde(default)]
    pub album: Option<String>,
    /// Source platform label (e.g. `youtube`, `direct`).
    pub platform: Option<String>,
    /// Container/format metadata (display only).
    pub format: Option<AudioFormat>,
    /// File extension of the saved bytes (e.g. `webm`, `m4a`).
    pub ext: Option<String>,
    /// Known total size in bytes, if known.
    pub total_bytes: Option<u64>,
    /// Optional thumbnail URL for display.
    pub thumbnail: Option<String>,
    /// Optional headers (UA/Referer/Origin) matched to the InnerTube client.
    pub headers: Option<HashMap<String, String>>,
    /// Expected duration in seconds if known up-front from metadata.
    #[serde(alias = "duration", alias = "duration_secs", default)]
    pub expected_duration_secs: Option<u32>,
}

/// Playlist download request — a pre-resolved list of items.
#[derive(Debug, Serialize, Deserialize)]
pub struct PlaylistDownloadRequest {
    pub items: Vec<DownloadRequest>,
    pub format: Option<AudioFormat>,
    pub max_items: Option<u32>,
}

/// Start downloading a single resolved audio track.
#[tauri::command]
pub async fn download_audio(
    request: DownloadRequest,
    app: AppHandle,
    downloader: State<'_, Downloader>,
) -> Result<DownloadProgress, String> {
    let host = request.url.split('/').nth(2).unwrap_or("unknown");
    let hdr_keys = request
        .headers
        .as_ref()
        .map(|h| h.keys().cloned().collect::<Vec<_>>().join(","))
        .unwrap_or_else(|| "-".to_string());
    info!(url = %request.url, host = %host, title = %request.title, platform = ?request.platform, ext = ?request.ext, total_bytes = ?request.total_bytes, headers = %hdr_keys, "Download audio requested");
    if request.url.len() > 200 {
        tracing::debug!(url = %request.url, headers = ?request.headers, "Full download request");
    }

    if !request.url.starts_with("https://") {
        error!(url = %request.url, "Rejected non-HTTPS download request");
        return Err("Only secure HTTPS URLs are supported".to_string());
    }

    let format = request.format.unwrap_or(AudioFormat::Mp3);
    let stream = if qjs_resolver::is_youtube_page_url(&request.url) {
        info!(url = %request.url, "Resolving YouTube page URL headlessly via QuickJS-ng");
        let mut opts = serde_json::json!({ "container": request.ext.as_deref().unwrap_or("auto") });
        let resolved = resolve_youtube_track_with_po_token(&app, &request.url, &mut opts).await?;
        if resolved.sabr.is_none() && !resolved.stream_url.starts_with("https://") {
            return Err("Resolved stream URL is not HTTPS".to_string());
        }
        StreamDownload {
            stream_url: resolved.stream_url,
            title: if request.title.trim().is_empty() {
                resolved.title
            } else {
                request.title.clone()
            },
            artist: request.artist.clone().or(resolved.artist),
            album: request.album.clone().or(resolved.album),
            platform: request
                .platform
                .clone()
                .or(resolved.platform)
                .unwrap_or_else(|| "youtube".to_string()),
            format,
            ext: request
                .ext
                .clone()
                .or(resolved.ext)
                .unwrap_or_else(|| format.extension().to_string()),
            total_bytes: request.total_bytes.or(resolved.total_bytes),
            thumbnail: request.thumbnail.clone().or(resolved.thumbnail),
            headers: request.headers.clone().or(resolved.headers),
            expected_duration_secs: request
                .expected_duration_secs
                .or(resolved.expected_duration_secs),
            sabr: resolved.sabr.clone(),
        }
    } else {
        StreamDownload {
            stream_url: request.url.clone(),
            title: request.title.clone(),
            artist: request.artist.clone(),
            album: request.album.clone(),
            platform: request
                .platform
                .clone()
                .unwrap_or_else(|| "unknown".to_string()),
            format,
            ext: request
                .ext
                .clone()
                .unwrap_or_else(|| format.extension().to_string()),
            total_bytes: request.total_bytes,
            thumbnail: request.thumbnail.clone(),
            headers: request.headers.clone(),
            expected_duration_secs: request.expected_duration_secs,
            sabr: None,
        }
    };

    let id = downloader.download(stream).await.map_err(|e| {
        error!(url = %request.url, host = %host, title = %request.title, error = %e, "Failed to start download — check logs for DIAGNOSTIC");
        format!("Failed to start download [{host}]: {e}")
    })?;

    let state = downloader
        .get_progress(id)
        .await
        .ok_or("Download not found after starting")?;

    // Stream progress + completion events to the frontend while the
    // download task runs. On failure the `error` field already contains
    // a verbose diagnostic (HTTP status + body snippet + host) built in
    // run_stream — it is emitted verbatim so the JS toast/logcat can show it.
    spawn_download_progress_emitter(app.clone(), (*downloader).clone(), id);

    Ok(state)
}

pub(crate) fn spawn_download_progress_emitter(
    app_handle: AppHandle,
    dl: Downloader,
    emit_id: Uuid,
) {
    tauri::async_runtime::spawn(async move {
        loop {
            match dl.get_progress(emit_id).await {
                Some(mut progress) => {
                    let _ = app_handle.emit("download:progress", &progress);
                    // `post_commit` is the one thing that can hold a *terminal*
                    // job back: the durable transition now happens the moment
                    // the rename lands, and the public copy, the cover art and
                    // the tags come after it. Emitting on the first terminal
                    // status would end this loop before those landed, so
                    // `download:completed` would carry the app-private path and
                    // no `publish_error` — the exact combination that v2.6.49
                    // made the UI explain and that DL-02's reordering would
                    // otherwise have silently undone.
                    let settled = matches!(
                        progress.status,
                        DownloadStatus::Completed
                            | DownloadStatus::Failed
                            | DownloadStatus::Cancelled
                    ) && !progress.post_commit;
                    if settled {
                        if progress.status == DownloadStatus::Failed {
                            let host = progress.url.split('/').nth(2).unwrap_or("unknown");
                            error!(download_id = %emit_id, host = %host, title = %progress.title, error = ?progress.error, url = %progress.url, downloaded = progress.downloaded_bytes, total = ?progress.total_bytes, "Emitting download:completed (failed) — DIAGNOSTIC visible to frontend/logcat");
                            warn!(download_id = %emit_id, "DIAGNOSTIC download_completed_failed id={} host={} title={} error={:?} downloaded={}/{:?} url={}", emit_id, host, progress.title, progress.error, progress.downloaded_bytes, progress.total_bytes, progress.url);
                        } else {
                            info!(download_id = %emit_id, status = %progress.status, "Emitting download:completed — ingesting directly into library");
                            if let Some(db) =
                                app_handle.try_state::<crate::infrastructure::database::Database>()
                            {
                                let repo: std::sync::Arc<dyn crate::domain::repositories::TrackRepository> = std::sync::Arc::new(
                                    crate::infrastructure::database::repositories::SqliteTrackRepository::new(std::sync::Arc::new(
                                        db.inner().clone(),
                                    )),
                                );
                                #[cfg(target_os = "android")]
                                let scanner =
                                    crate::infrastructure::filesystem::AndroidScanner::new();
                                #[cfg(not(target_os = "android"))]
                                let scanner = crate::infrastructure::filesystem::DesktopScanner::default_audio();

                                let mut candidates = Vec::new();
                                if let Ok(app_dir) = app_handle.path().app_data_dir() {
                                    if let Some(file_name) = progress
                                        .output_path
                                        .as_ref()
                                        .and_then(|p| std::path::Path::new(p).file_name())
                                    {
                                        candidates.push(app_dir.join("downloads").join(file_name));
                                    }
                                }
                                if let Some(ref out) = progress.output_path {
                                    candidates.push(std::path::PathBuf::from(out));
                                }

                                for p in candidates {
                                    if p.exists() && scanner.process_file(&p, &repo).await.is_ok() {
                                        if let Ok(Some(track)) =
                                            repo.find_by_path(&p.to_string_lossy()).await
                                        {
                                            progress.track_id = Some(track.id);
                                            info!(track_id = %track.id, path = %p.display(), "Immediate download ingestion succeeded");
                                            break;
                                        }
                                    }
                                }
                            }
                        }
                        let _ = app_handle.emit("download:completed", &progress);
                        // Also emit a dedicated diagnostic event so even if the
                        // frontend misses `completed`, the JS console (mirrored to
                        // logcat via webview-log-js-console-messages) still shows it.
                        if progress.status == DownloadStatus::Failed {
                            let diag = format!(
                                "DIAGNOSTIC download_failed id={} host={} title={} status={} error={:?} downloaded={}/{:?} url={}",
                                emit_id,
                                progress.url.split('/').nth(2).unwrap_or("unknown"),
                                progress.title,
                                progress.status,
                                progress.error,
                                progress.downloaded_bytes,
                                progress.total_bytes,
                                progress.url
                            );
                            let _ = app_handle.emit("download:diagnostic", diag);
                        }
                        break;
                    }
                }
                None => break,
            }
            tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        }
    });
}

/// Start downloading a playlist (one download per pre-resolved item).
#[tauri::command]
pub async fn download_playlist(
    request: PlaylistDownloadRequest,
    app: AppHandle,
    downloader: State<'_, Downloader>,
) -> Result<Vec<DownloadProgress>, String> {
    info!(count = request.items.len(), "Playlist download requested");

    let max_items = request.max_items.unwrap_or(25) as usize;
    let mut results: Vec<DownloadProgress> = Vec::new();

    for item in request.items.into_iter().take(max_items) {
        if !item.url.starts_with("https://") {
            error!(url = %item.url, "Skipping non-https playlist item");
            continue;
        }

        let format = item.format.or(request.format).unwrap_or(AudioFormat::Mp3);
        let stream = StreamDownload {
            stream_url: item.url.clone(),
            title: item.title.clone(),
            artist: item.artist,
            album: item.album,
            platform: item
                .platform
                .clone()
                .unwrap_or_else(|| "unknown".to_string()),
            format,
            ext: item
                .ext
                .clone()
                .unwrap_or_else(|| format.extension().to_string()),
            total_bytes: item.total_bytes,
            thumbnail: item.thumbnail,
            headers: item.headers.clone(),
            expected_duration_secs: item.expected_duration_secs,
            sabr: None,
        };

        match downloader.download(stream).await {
            Ok(id) => {
                spawn_download_progress_emitter(app.clone(), (*downloader).clone(), id);
                if let Some(progress) = downloader.get_progress(id).await {
                    results.push(progress);
                }
            }
            Err(e) => {
                error!(url = %item.url, error = %e, "Failed to queue playlist track");
            }
        }
    }

    Ok(results)
}

/// Pause an in-progress download.
#[tauri::command]
pub async fn pause_download(id: Uuid, downloader: State<'_, Downloader>) -> Result<(), String> {
    info!(download_id = %id, "Pause download requested");

    downloader.pause(id).await.map_err(|e| {
        error!(error = %e, "Failed to pause download");
        e.to_string()
    })
}

/// Resume a paused download.
#[tauri::command]
pub async fn resume_download(id: Uuid, downloader: State<'_, Downloader>) -> Result<(), String> {
    info!(download_id = %id, "Resume download requested");

    downloader.resume(id).await.map_err(|e| {
        error!(error = %e, "Failed to resume download");
        e.to_string()
    })
}

/// Cancel a download (queued or in-progress).
#[tauri::command]
pub async fn cancel_download(id: Uuid, downloader: State<'_, Downloader>) -> Result<(), String> {
    info!(download_id = %id, "Cancel download requested");

    downloader.cancel(id).await.map_err(|e| {
        error!(error = %e, "Failed to cancel download");
        e.to_string()
    })
}

/// Get current progress for a specific download.
#[tauri::command]
pub async fn get_download_progress(
    id: Uuid,
    downloader: State<'_, Downloader>,
) -> Result<Option<DownloadProgress>, String> {
    info!(download_id = %id, "Get download progress requested");

    Ok(downloader.get_progress(id).await)
}

/// List all active downloads.
#[tauri::command]
pub async fn list_downloads(
    downloader: State<'_, Downloader>,
) -> Result<Vec<DownloadProgress>, String> {
    info!("List downloads requested");

    Ok(downloader.list_active().await)
}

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
#[derive(Debug, Serialize, Deserialize)]
pub struct HttpFetchResponse {
    pub status: u16,
    pub status_text: String,
    pub headers: HashMap<String, String>,
    pub body: String,
    pub body_base64: Option<String>,
}

/// Native HTTP fetch command executed via reqwest without browser CORS restrictions.
///
/// Egress is restricted to the YouTube/InnerTube infrastructure the frontend
/// resolver legitimately needs (see `ui/js/youtube.js`) to prevent the command
/// from being abused as an SSRF primitive against internal/metadata endpoints.
#[tauri::command]
pub async fn http_fetch(request: HttpFetchRequest) -> Result<HttpFetchResponse, String> {
    let url = reqwest::Url::parse(&request.url)
        .map_err(|e| format!("Invalid URL '{}': {e}", request.url))?;
    if url.scheme() != "https" {
        warn!(url = %request.url, "Rejected non-HTTPS native fetch");
        return Err("Only HTTPS URLs are permitted for native fetch".to_string());
    }
    let host = url.host_str().unwrap_or_default();
    if host.is_empty() {
        return Err("URL has no host".to_string());
    }
    if !qjs_resolver::host_is_allowed_egress(host) {
        warn!(host = %host, "Blocked native fetch to non-allowlisted host");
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

    let mut req_builder = client.request(method, &request.url);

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
                    req_builder = req_builder.header(name, val);
                }
            }
        }
    }

    if let Some(b64) = request.body_base64.as_deref() {
        if !b64.is_empty() {
            let bytes = base64::engine::general_purpose::STANDARD
                .decode(b64)
                .map_err(|e| format!("Invalid body_base64: {e}"))?;
            req_builder = req_builder.body(bytes);
        }
    } else if let Some(body) = request.body {
        req_builder = req_builder.body(body);
    }

    let response = req_builder
        .send()
        .await
        .map_err(|e| format!("HTTP request to {} failed: {e}", request.url))?;

    let status = response.status().as_u16();
    let status_text = response
        .status()
        .canonical_reason()
        .unwrap_or("")
        .to_string();

    let mut resp_headers = HashMap::new();
    for (k, v) in response.headers() {
        if k.as_str().eq_ignore_ascii_case("content-encoding")
            || k.as_str().eq_ignore_ascii_case("content-length")
        {
            continue;
        }
        if let Ok(v_str) = v.to_str() {
            resp_headers.insert(k.as_str().to_string(), v_str.to_string());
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
        headers: resp_headers,
        body,
        body_base64: Some(body_base64),
    })
}

/// Register a stream URL and headers with the local streaming proxy.
/// Returns the local proxy URL (e.g. `http://127.0.0.1:<port>/stream/<id>`).
#[tauri::command]
pub async fn register_stream_url(
    stream_url: String,
    headers: Option<HashMap<String, String>>,
    proxy: State<'_, StreamProxy>,
) -> Result<String, String> {
    let headers = headers.unwrap_or_default();
    Ok(proxy.register(stream_url, headers).await)
}

async fn attach_po_token_if_available(
    app: &AppHandle,
    url: &str,
    opts: &mut serde_json::Value,
    force_refresh: bool,
) {
    let Some(harvester) = app.try_state::<PoTokenHarvester>() else {
        return;
    };
    let Some(video_id) = qjs_resolver::extract_youtube_video_id(url) else {
        return;
    };
    let client_name = opts.get("client").and_then(|v| v.as_str()).unwrap_or("WEB");
    let cache_key = PoTokenCache::build_cache_key(client_name, "global");

    match harvester
        .get_or_harvest(app, &video_id, client_name, &cache_key, force_refresh)
        .await
    {
        Ok(token) => {
            qjs_resolver::inject_po_token_opts(opts, &token.po_token, &token.visitor_data);
        }
        Err(e) => {
            warn!(video_id = %video_id, error = %e, "PO-token harvest unavailable; proceeding without injected token");
        }
    }
}

async fn resolve_youtube_track_with_po_token(
    app: &AppHandle,
    url: &str,
    opts: &mut serde_json::Value,
) -> Result<qjs_resolver::ResolvedTrack, String> {
    attach_po_token_if_available(app, url, opts, false).await;
    match qjs_resolver::resolve_youtube_url(url, opts.clone()).await {
        Ok(track) => Ok(track),
        Err(err) if qjs_resolver::is_pot_or_403_error(&err) => {
            warn!(url = %url, error = %err, "Resolver returned 403/PO-token error; forcing WebView re-harvest and retrying once");
            // Strip previous token so the freshly harvested one is injected.
            if let Some(map) = opts.as_object_mut() {
                map.remove("poToken");
                map.remove("po_token");
                map.remove("visitorData");
                map.remove("visitor_data");
            }
            attach_po_token_if_available(app, url, opts, true).await;
            qjs_resolver::resolve_youtube_url(url, opts.clone()).await
        }
        Err(err) => Err(err),
    }
}

/// Resolve a user-facing YouTube URL into a direct audio stream payload
/// headlessly via the embedded QuickJS-ng runtime.
#[tauri::command]
pub async fn resolve_audio_url(
    app: AppHandle,
    url: String,
    options: Option<serde_json::Value>,
) -> Result<serde_json::Value, String> {
    if !qjs_resolver::is_youtube_page_url(&url) {
        return Err("Only YouTube URLs are supported by resolve_audio_url".to_string());
    }
    let mut opts = options.unwrap_or_else(|| serde_json::json!({}));
    attach_po_token_if_available(&app, &url, &mut opts, false).await;
    match qjs_resolver::resolve_youtube_json(&url, opts.clone()).await {
        Ok(val) => Ok(val),
        Err(err) if qjs_resolver::is_pot_or_403_error(&err) => {
            warn!(url = %url, error = %err, "resolve_audio_url hit 403/PO-token error; forcing WebView re-harvest and retrying once");
            if let Some(map) = opts.as_object_mut() {
                map.remove("poToken");
                map.remove("po_token");
                map.remove("visitorData");
                map.remove("visitor_data");
            }
            attach_po_token_if_available(&app, &url, &mut opts, true).await;
            qjs_resolver::resolve_youtube_json(&url, opts).await
        }
        Err(err) => Err(err),
    }
}

/// Search YouTube headlessly via the embedded QuickJS-ng runtime.
#[tauri::command]
pub async fn search_audio(
    query: String,
    options: Option<serde_json::Value>,
) -> Result<serde_json::Value, String> {
    qjs_resolver::search_youtube(&query, options.unwrap_or_else(|| serde_json::json!({}))).await
}

/// Expand a YouTube playlist URL or ID headlessly via the embedded QuickJS-ng runtime.
#[tauri::command]
pub async fn get_audio_playlist(
    url: String,
    options: Option<serde_json::Value>,
) -> Result<serde_json::Value, String> {
    qjs_resolver::get_youtube_playlist(&url, options.unwrap_or_else(|| serde_json::json!({}))).await
}
