//! Tauri-free download and post-download ingestion service.
//!
//! Wraps [`Downloader`] with the request resolution, playlist expansion,
//! progress polling and library ingestion logic previously embedded in the
//! command handlers.

use crate::application::attestation::PoTokenService;
use crate::application::resolver;
use crate::domain::models::{AudioFormat, DownloadProgress, DownloadStatus, Track};
use crate::domain::repositories::TrackRepository;
use crate::infrastructure::media::downloader::{Downloader, StreamDownload};
use crate::infrastructure::media::po_token_harvester::HarvesterAppContext;
use crate::infrastructure::media::qjs_resolver::{self, ResolvedTrack};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tracing::{error, info, warn};
use uuid::Uuid;

/// A single resolved download request.
///
/// The `url` is normally a direct HTTPS audio stream URL. A YouTube page URL
/// is also accepted and resolved through the embedded resolver before the
/// transfer starts.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DownloadRequest {
    /// Resolved direct audio stream URL (https), or a YouTube page URL.
    pub url: String,
    /// Display title.
    pub title: String,
    /// Optional artist, written into the downloaded file's tags.
    #[serde(default)]
    pub artist: Option<String>,
    /// Optional album, written into the downloaded file's tags.
    #[serde(default)]
    pub album: Option<String>,
    /// Source platform label (e.g. `youtube`, `direct`).
    #[serde(default)]
    pub platform: Option<String>,
    /// Container/format metadata (display only).
    #[serde(default)]
    pub format: Option<AudioFormat>,
    /// File extension of the saved bytes (e.g. `webm`, `m4a`).
    #[serde(default)]
    pub ext: Option<String>,
    /// Known total size in bytes, if known.
    #[serde(default)]
    pub total_bytes: Option<u64>,
    /// Optional thumbnail URL for display.
    #[serde(default)]
    pub thumbnail: Option<String>,
    /// Optional headers (UA/Referer/Origin) matched to the InnerTube client.
    #[serde(default)]
    pub headers: Option<HashMap<String, String>>,
    /// Expected duration in seconds if known up-front from metadata.
    #[serde(alias = "duration", alias = "duration_secs", default)]
    pub expected_duration_secs: Option<u32>,
}

/// Playlist download request — a pre-resolved list of items.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlaylistDownloadRequest {
    pub items: Vec<DownloadRequest>,
    #[serde(default)]
    pub format: Option<AudioFormat>,
    #[serde(default)]
    pub max_items: Option<u32>,
}

/// Result of waiting for a download to reach a settled terminal state.
#[derive(Debug, Clone)]
pub struct DownloadOutcome {
    pub progress: DownloadProgress,
    pub track: Option<Track>,
}

/// Validate that a download URL is HTTPS.
pub fn validate_stream_url(url: &str) -> Result<(), String> {
    if !url.starts_with("https://") {
        return Err("Only secure HTTPS URLs are supported".to_string());
    }
    Ok(())
}

/// Infer the audio container from the last path segment of a direct URL.
///
/// Query strings and fragments are ignored so signed URLs still resolve to
/// their real extension. Returns `None` for unknown or missing extensions.
pub fn infer_direct_format(url: &str) -> Option<AudioFormat> {
    let without_query = url
        .split(['?', '#'])
        .next()
        .unwrap_or(url)
        .trim_end_matches('/');
    let file_name = without_query.rsplit('/').next()?;
    let (_, ext) = file_name.rsplit_once('.')?;
    AudioFormat::from_extension(ext)
}

/// Build a [`StreamDownload`] from a request and an optional resolver result.
///
/// When `resolved` is supplied (a YouTube page URL resolved beforehand), its
/// metadata fills any gaps in the request with request-supplied values taking
/// precedence.
pub fn build_stream_download(
    request: &DownloadRequest,
    resolved: Option<&ResolvedTrack>,
) -> Result<StreamDownload, String> {
    validate_stream_url(&request.url)?;
    let format = request.format.unwrap_or(AudioFormat::Mp3);

    match resolved {
        Some(resolved) => {
            if resolved.sabr.is_none() && !resolved.stream_url.starts_with("https://") {
                return Err("Resolved stream URL is not HTTPS".to_string());
            }
            let title = if request.title.trim().is_empty() {
                resolved.title.clone()
            } else {
                request.title.clone()
            };
            let ext = request
                .ext
                .clone()
                .or_else(|| resolved.ext.clone())
                .unwrap_or_else(|| format.extension().to_string());
            Ok(StreamDownload {
                stream_url: resolved.stream_url.clone(),
                title,
                artist: request.artist.clone().or_else(|| resolved.artist.clone()),
                album: request.album.clone().or_else(|| resolved.album.clone()),
                platform: request
                    .platform
                    .clone()
                    .or_else(|| resolved.platform.clone())
                    .unwrap_or_else(|| "youtube".to_string()),
                format,
                ext,
                total_bytes: request.total_bytes.or(resolved.total_bytes),
                thumbnail: request
                    .thumbnail
                    .clone()
                    .or_else(|| resolved.thumbnail.clone()),
                headers: request.headers.clone().or_else(|| resolved.headers.clone()),
                expected_duration_secs: request
                    .expected_duration_secs
                    .or(resolved.expected_duration_secs)
                    .or(resolved.duration_secs)
                    .or(resolved.duration),
                sabr: resolved.sabr.clone(),
            })
        }
        None => {
            let format = request
                .format
                .or_else(|| infer_direct_format(&request.url))
                .unwrap_or(format);
            Ok(StreamDownload {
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
            })
        }
    }
}

/// Candidate on-disk paths for a completed download, in priority order.
pub fn completion_candidates(
    output_dir: &Path,
    app_data_dir: Option<&Path>,
    output_path: Option<&str>,
) -> Vec<PathBuf> {
    let mut candidates: Vec<PathBuf> = Vec::new();
    let file_name = output_path
        .and_then(|p| Path::new(p).file_name())
        .map(|name| name.to_os_string());

    if let (Some(app_dir), Some(name)) = (app_data_dir, file_name.as_ref()) {
        candidates.push(app_dir.join("downloads").join(name));
    }
    if let Some(name) = file_name.as_ref() {
        candidates.push(output_dir.join(name));
    }
    if let Some(out) = output_path {
        candidates.push(PathBuf::from(out));
    }

    let mut deduped = Vec::with_capacity(candidates.len());
    for candidate in candidates {
        if !deduped.contains(&candidate) {
            deduped.push(candidate);
        }
    }
    deduped
}

/// Download service coupling `Downloader` with resolution and ingestion.
#[derive(Clone)]
pub struct DownloadService {
    downloader: Downloader,
    output_dir: PathBuf,
    app_data_dir: Option<PathBuf>,
    track_repo: Option<Arc<dyn TrackRepository>>,
}

impl DownloadService {
    /// Create a service around `downloader`, whose output directory is `output_dir`.
    pub fn new(downloader: Downloader, output_dir: PathBuf) -> Self {
        Self {
            downloader,
            output_dir,
            app_data_dir: None,
            track_repo: None,
        }
    }

    /// Set the app data directory used to find sandboxed downloads.
    pub fn with_app_data_dir(mut self, app_data_dir: PathBuf) -> Self {
        self.app_data_dir = Some(app_data_dir);
        self
    }

    /// Attach a track repository so completed downloads are ingested directly
    /// into the SQLite library.
    pub fn with_track_repo(mut self, track_repo: Arc<dyn TrackRepository>) -> Self {
        self.track_repo = Some(track_repo);
        self
    }

    /// Access the underlying downloader.
    pub fn downloader(&self) -> &Downloader {
        &self.downloader
    }

    /// Resolve a request (including YouTube page URLs) into a stream job.
    pub async fn prepare_stream(
        &self,
        request: &DownloadRequest,
        po_tokens: Option<&PoTokenService>,
        ctx: &HarvesterAppContext,
    ) -> Result<StreamDownload, String> {
        validate_stream_url(&request.url)?;
        if qjs_resolver::is_youtube_page_url(&request.url) {
            let mut opts = serde_json::json!({
                "container": request.ext.as_deref().unwrap_or("auto"),
            });
            let resolved =
                resolver::resolve_youtube_track_with_retry(po_tokens, ctx, &request.url, &mut opts)
                    .await?;
            build_stream_download(request, Some(&resolved))
        } else {
            build_stream_download(request, None)
        }
    }

    async fn prepare_stream_without_po_tokens(
        &self,
        request: &DownloadRequest,
    ) -> Result<StreamDownload, String> {
        validate_stream_url(&request.url)?;
        if qjs_resolver::is_youtube_page_url(&request.url) {
            let opts = serde_json::json!({
                "container": request.ext.as_deref().unwrap_or("auto"),
            });
            let resolved =
                resolver::resolve_youtube_track_without_po_tokens(&request.url, &opts).await?;
            build_stream_download(request, Some(&resolved))
        } else {
            build_stream_download(request, None)
        }
    }

    async fn start_stream_download(
        &self,
        request: &DownloadRequest,
        stream: StreamDownload,
    ) -> Result<DownloadProgress, String> {
        let host = request
            .url
            .split('/')
            .nth(2)
            .unwrap_or("unknown")
            .to_string();

        let id = self.downloader.download(stream).await.map_err(|e| {
            error!(
                url = %request.url,
                host = %host,
                title = %request.title,
                error = %e,
                "Failed to start download"
            );
            format!("Failed to start download [{host}]: {e}")
        })?;

        self.downloader
            .get_progress(id)
            .await
            .ok_or_else(|| "Download not found after starting".to_string())
    }

    /// Start a download, resolving a YouTube page URL when needed.
    pub async fn start_download(
        &self,
        request: DownloadRequest,
        po_tokens: Option<&PoTokenService>,
        ctx: &HarvesterAppContext,
    ) -> Result<DownloadProgress, String> {
        let stream = self.prepare_stream(&request, po_tokens, ctx).await?;
        self.start_stream_download(&request, stream).await
    }

    /// Start a download without a PO-token/UI harvest context.
    pub async fn start_download_without_po_tokens(
        &self,
        request: DownloadRequest,
    ) -> Result<DownloadProgress, String> {
        let stream = self.prepare_stream_without_po_tokens(&request).await?;
        self.start_stream_download(&request, stream).await
    }

    /// Convenience alias for [`DownloadService::start_download`].
    pub async fn download_audio(
        &self,
        request: DownloadRequest,
        po_tokens: Option<&PoTokenService>,
        ctx: &HarvesterAppContext,
    ) -> Result<DownloadProgress, String> {
        self.start_download(request, po_tokens, ctx).await
    }

    /// Start one download per pre-resolved playlist item.
    pub async fn download_playlist(
        &self,
        request: PlaylistDownloadRequest,
    ) -> Result<Vec<DownloadProgress>, String> {
        let max_items = request.max_items.unwrap_or(25) as usize;
        let mut results = Vec::new();

        for mut item in request.items.into_iter().take(max_items) {
            if !item.url.starts_with("https://") {
                warn!(url = %item.url, "Skipping non-https playlist item");
                continue;
            }
            if item.format.is_none() {
                item.format = request.format;
            }
            let stream = match build_stream_download(&item, None) {
                Ok(stream) => stream,
                Err(e) => {
                    warn!(url = %item.url, error = %e, "Skipping invalid playlist item");
                    continue;
                }
            };

            match self.downloader.download(stream).await {
                Ok(id) => {
                    if let Some(progress) = self.downloader.get_progress(id).await {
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
    pub async fn pause(&self, id: Uuid) -> Result<(), String> {
        self.downloader.pause(id).await.map_err(|e| e.to_string())
    }

    /// Resume a paused download.
    pub async fn resume(&self, id: Uuid) -> Result<(), String> {
        self.downloader.resume(id).await.map_err(|e| e.to_string())
    }

    /// Cancel a queued, paused or in-progress download.
    pub async fn cancel(&self, id: Uuid) -> Result<(), String> {
        self.downloader.cancel(id).await.map_err(|e| e.to_string())
    }

    /// Fetch the current progress snapshot for one download.
    pub async fn progress(&self, id: Uuid) -> Option<DownloadProgress> {
        self.downloader.get_progress(id).await
    }

    /// List all active/retained download progress entries.
    pub async fn list_active(&self) -> Vec<DownloadProgress> {
        self.downloader.list_active().await
    }

    /// Ingest a completed download into the library when a repository is attached.
    ///
    /// Checks the sandboxed app-data path, the configured download output
    /// directory and the reported output path, updating `progress.track_id`.
    pub async fn ingest_completed(&self, progress: &mut DownloadProgress) -> Option<Track> {
        let repo = self.track_repo.as_ref()?;
        let candidates = completion_candidates(
            &self.output_dir,
            self.app_data_dir.as_deref(),
            progress.output_path.as_deref(),
        );

        #[cfg(target_os = "android")]
        let scanner = crate::infrastructure::filesystem::AndroidScanner::new();
        #[cfg(not(target_os = "android"))]
        let scanner = crate::infrastructure::filesystem::DesktopScanner::default_audio();

        for path in candidates {
            if !path.exists() {
                continue;
            }
            if scanner.process_file(&path, repo).await.is_ok() {
                if let Ok(Some(track)) = repo.find_by_path(&path.to_string_lossy()).await {
                    progress.track_id = Some(track.id);
                    info!(
                        track_id = %track.id,
                        path = %path.display(),
                        "Immediate download ingestion succeeded"
                    );
                    return Some(track);
                }
            }
        }
        None
    }

    /// Poll until a download reaches a settled terminal state, invoking
    /// `on_progress` on every observed snapshot. Completed downloads are
    /// ingested into the library when a repository is attached.
    pub async fn wait_for_settled<F>(
        &self,
        id: Uuid,
        poll_interval: Duration,
        mut on_progress: F,
    ) -> Result<DownloadOutcome, String>
    where
        F: FnMut(&DownloadProgress),
    {
        loop {
            match self.downloader.get_progress(id).await {
                Some(mut progress) => {
                    on_progress(&progress);
                    let terminal = matches!(
                        progress.status,
                        DownloadStatus::Completed
                            | DownloadStatus::Failed
                            | DownloadStatus::Cancelled
                    ) && !progress.post_commit;
                    if terminal {
                        let track = if progress.status == DownloadStatus::Completed {
                            self.ingest_completed(&mut progress).await
                        } else {
                            None
                        };
                        return Ok(DownloadOutcome { progress, track });
                    }
                }
                None => return Err(format!("Download {id} not found")),
            }
            tokio::time::sleep(poll_interval).await;
        }
    }

    /// Read the proxy-local URL for a resolved stream from [`StreamProxy`].
    pub async fn register_stream(
        proxy: &crate::infrastructure::media::StreamProxy,
        stream_url: String,
        headers: Option<HashMap<String, String>>,
    ) -> String {
        proxy
            .register(stream_url, headers.unwrap_or_default())
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_request(url: &str) -> DownloadRequest {
        DownloadRequest {
            url: url.to_string(),
            title: "Song".to_string(),
            artist: None,
            album: None,
            platform: None,
            format: None,
            ext: None,
            total_bytes: None,
            thumbnail: None,
            headers: None,
            expected_duration_secs: None,
        }
    }

    #[test]
    fn validate_stream_url_only_accepts_https() {
        assert!(validate_stream_url("https://example.com/audio.m4a").is_ok());
        assert!(validate_stream_url("http://example.com/audio.m4a").is_err());
        assert!(validate_stream_url("").is_err());
    }

    #[test]
    fn direct_request_infers_container_from_url_extension() {
        let req = sample_request("https://cdn.example.com/a.webm?token=abc");
        let stream = build_stream_download(&req, None).unwrap();
        assert_eq!(
            stream.stream_url,
            "https://cdn.example.com/a.webm?token=abc"
        );
        assert_eq!(stream.title, "Song");
        assert_eq!(stream.format, AudioFormat::Webm);
        assert_eq!(stream.ext, "webm");
        assert_eq!(stream.platform, "unknown");

        let req = sample_request("https://cdn.example.com/a.m4a#t=3");
        let stream = build_stream_download(&req, None).unwrap();
        assert_eq!(stream.format, AudioFormat::M4a);
        assert_eq!(stream.ext, "m4a");
    }

    #[test]
    fn direct_request_builds_stream_with_defaults() {
        let req = sample_request("https://cdn.example.com/stream");
        let stream = build_stream_download(&req, None).unwrap();
        assert_eq!(stream.stream_url, "https://cdn.example.com/stream");
        assert_eq!(stream.title, "Song");
        assert_eq!(stream.format, AudioFormat::Mp3);
        assert_eq!(stream.ext, "mp3");
        assert_eq!(stream.platform, "unknown");
    }

    #[test]
    fn resolved_request_prefers_request_fields_and_fills_gaps() {
        let resolved = ResolvedTrack {
            kind: Some("track".to_string()),
            stream_url: "https://rr1.googlevideo.com/videoplayback".to_string(),
            title: "Resolved Title".to_string(),
            artist: Some("Resolved Artist".to_string()),
            author: None,
            album: Some("Resolved Album".to_string()),
            platform: Some("youtube".to_string()),
            ext: Some("m4a".to_string()),
            total_bytes: Some(1234),
            thumbnail: Some("https://i.ytimg.com/x.jpg".to_string()),
            headers: Some(HashMap::from([(
                "User-Agent".to_string(),
                "UA".to_string(),
            )])),
            expected_duration_secs: Some(180),
            duration: None,
            duration_secs: None,
            client: Some("ANDROID_VR".to_string()),
            sabr: None,
        };
        let mut req = sample_request("https://www.youtube.com/watch?v=abc");
        req.title = "  ".to_string();
        req.ext = Some("webm".to_string());
        req.expected_duration_secs = Some(200);

        let stream = build_stream_download(&req, Some(&resolved)).unwrap();
        assert_eq!(stream.stream_url, resolved.stream_url);
        assert_eq!(stream.title, "Resolved Title");
        assert_eq!(stream.artist.as_deref(), Some("Resolved Artist"));
        assert_eq!(stream.album.as_deref(), Some("Resolved Album"));
        assert_eq!(stream.ext, "webm");
        assert_eq!(stream.total_bytes, Some(1234));
        assert_eq!(stream.expected_duration_secs, Some(200));
        assert_eq!(stream.platform, "youtube");
        assert_eq!(
            stream.headers.as_ref().and_then(|h| h.get("User-Agent")),
            Some(&"UA".to_string())
        );
    }

    #[test]
    fn sabr_resolved_track_builds_stream_with_opaque_config() {
        let sabr_cfg = serde_json::json!({
            "server_abr_streaming_url": "https://rr---sn.example.com/abr",
            "video_playback_ustreamer_config": "e30=",
            "client": "ANDROID_VR",
            "client_info": { "clientName": 3 },
            "formats": [],
            "audio_itag": 140,
            "po_token": null,
            "visitor_data": null
        });
        let resolved = ResolvedTrack {
            kind: Some("sabr".to_string()),
            // The placeholder keeps the http(s) URL check satisfied; the
            // real transfer is driven by the opaque `sabr` config.
            stream_url: "sabr://sabr".to_string(),
            title: "Sabr Track".to_string(),
            artist: None,
            author: None,
            album: None,
            platform: Some("youtube".to_string()),
            ext: None,
            total_bytes: None,
            thumbnail: None,
            headers: None,
            expected_duration_secs: None,
            duration: None,
            duration_secs: None,
            client: None,
            sabr: Some(sabr_cfg),
        };
        let req = sample_request("https://www.youtube.com/watch?v=abc");
        let stream = build_stream_download(&req, Some(&resolved)).unwrap();
        assert_eq!(stream.stream_url, "sabr://sabr");
        let cfg = stream
            .sabr
            .as_ref()
            .expect("sabr config carried on the stream");
        assert_eq!(
            cfg["server_abr_streaming_url"],
            "https://rr---sn.example.com/abr"
        );
    }

    #[test]
    fn resolved_non_https_stream_is_rejected() {
        let mut resolved = ResolvedTrack {
            kind: None,
            stream_url: "http://insecure.example.com/x".to_string(),
            title: "Bad".to_string(),
            artist: None,
            author: None,
            album: None,
            platform: None,
            ext: None,
            total_bytes: None,
            thumbnail: None,
            headers: None,
            expected_duration_secs: None,
            duration: None,
            duration_secs: None,
            client: None,
            sabr: None,
        };
        let req = sample_request("https://www.youtube.com/watch?v=abc");
        assert!(build_stream_download(&req, Some(&resolved)).is_err());
        resolved.stream_url = "https://ok.example.com/x".to_string();
        assert!(build_stream_download(&req, Some(&resolved)).is_ok());
    }

    #[test]
    fn completion_candidates_prioritizes_and_dedupes() {
        let output_dir = Path::new("/app/downloads");
        let app_data = Path::new("/app");
        let output = "/app/downloads/track.m4a";
        let candidates = completion_candidates(output_dir, Some(app_data), Some(output));
        assert_eq!(candidates, vec![PathBuf::from("/app/downloads/track.m4a")]);

        let candidates =
            completion_candidates(output_dir, Some(app_data), Some("/other/place/track.m4a"));
        assert_eq!(
            candidates,
            vec![
                PathBuf::from("/app/downloads/track.m4a"),
                PathBuf::from("/other/place/track.m4a"),
            ]
        );
    }
}
