//! Tauri-free library management service.
//!
//! Wraps track repository access, filesystem scanning, audio import, metadata
//! editing, favorites, and validated artwork data-URL loading. The service
//! owns no UI runtime state; progress is reported through a caller-supplied
//! callback.

use crate::domain::models::{ScanSummary, Track, TrackFilter, TrackMetadataUpdate};
use crate::domain::repositories::TrackRepository;
use crate::domain::services::SyncService;
use crate::infrastructure::database::repositories::SqliteTrackRepository;
use crate::infrastructure::database::Database;
use crate::infrastructure::filesystem::scanner::ScanProgress;
use base64::Engine;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tracing::{error, info, warn};
use uuid::Uuid;

/// Maximum size of artwork served through [`LibraryService::media_data_url`].
pub const MEDIA_DATA_URL_MAX_BYTES: u64 = 10 * 1024 * 1024;

/// Paginated tracks query result.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TracksPage {
    pub tracks: Vec<Track>,
    pub total: usize,
    pub offset: usize,
    pub limit: usize,
}

/// Decode an import payload from raw bytes or a base64 string.
pub fn decode_import_payload(
    data: Option<Vec<u8>>,
    data_base64: Option<String>,
) -> Result<Vec<u8>, String> {
    match (data, data_base64) {
        (Some(bytes), _) => Ok(bytes),
        (_, Some(b64)) => base64::engine::general_purpose::STANDARD
            .decode(b64.trim())
            .map_err(|e| format!("Invalid base64 payload: {e}")),
        (None, None) => Err("No audio data provided".to_string()),
    }
}

/// Map an image file extension (case-insensitive) to its MIME type.
pub fn image_mime_for_extension(extension: &str) -> Option<&'static str> {
    match extension.to_ascii_lowercase().as_str() {
        "jpg" | "jpeg" => Some("image/jpeg"),
        "png" => Some("image/png"),
        "webp" => Some("image/webp"),
        _ => None,
    }
}

/// Strip query parameters and return the lowercase extension of a path.
pub fn sanitized_path_and_extension(path: &str) -> (String, String) {
    let clean = path.split('?').next().unwrap_or(path).to_string();
    let extension = Path::new(&clean)
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_lowercase())
        .unwrap_or_default();
    (clean, extension)
}

/// Return `true` when `canonical` lies inside at least one canonical root.
pub fn path_within_roots(canonical: &Path, roots: &[PathBuf]) -> bool {
    !roots.is_empty() && roots.iter().any(|root| canonical.starts_with(root))
}

/// Apply a metadata update to a track in place.
pub fn apply_metadata_update(track: &mut Track, update: TrackMetadataUpdate) {
    if let Some(title) = update.title {
        track.title = title;
    }
    if let Some(artist) = update.artist {
        track.artist = Some(artist);
    }
    if let Some(album) = update.album {
        track.album = Some(album);
    }
    if let Some(album_artist) = update.album_artist {
        track.album_artist = Some(album_artist);
    }
    if let Some(genre) = update.genre {
        track.genre = Some(genre);
    }
    if let Some(year) = update.year {
        track.year = Some(year);
    }
    if let Some(track_number) = update.track_number {
        track.track_number = Some(track_number);
    }
    if let Some(disc_number) = update.disc_number {
        track.disc_number = Some(disc_number);
    }
}

/// Library facade over SQLite tracks, filesystem scanners and artwork storage.
#[derive(Clone)]
pub struct LibraryService {
    track_repo: Arc<dyn TrackRepository>,
    app_data_dir: PathBuf,
    app_cache_dir: Option<PathBuf>,
    sync_service: Option<Arc<SyncService>>,
}

impl LibraryService {
    /// Create a service backed by `track_repo` and `app_data_dir`.
    pub fn new(track_repo: Arc<dyn TrackRepository>, app_data_dir: PathBuf) -> Self {
        Self {
            track_repo,
            app_data_dir,
            app_cache_dir: None,
            sync_service: None,
        }
    }

    /// Build a service directly from a database handle.
    pub fn from_database(db: &Database, app_data_dir: PathBuf) -> Self {
        let repo: Arc<dyn TrackRepository> =
            Arc::new(SqliteTrackRepository::new(Arc::new(db.clone())));
        Self::new(repo, app_data_dir)
    }

    /// Set the app cache directory (used as an artwork allowlist root).
    pub fn with_cache_dir(mut self, app_cache_dir: PathBuf) -> Self {
        self.app_cache_dir = Some(app_cache_dir);
        self
    }

    /// Attach a sync service for resolving `sync-art://` artwork paths.
    pub fn with_sync_service(mut self, sync_service: Arc<SyncService>) -> Self {
        self.sync_service = Some(sync_service);
        self
    }

    /// Access the underlying track repository.
    pub fn track_repo(&self) -> &Arc<dyn TrackRepository> {
        &self.track_repo
    }

    /// Return the sandboxed music directory (`<app_data_dir>/music`).
    pub fn music_dir(&self) -> PathBuf {
        self.app_data_dir.join("music")
    }

    /// Get a paginated, optionally filtered list of tracks.
    pub async fn get_tracks(&self, filter: Option<TrackFilter>) -> Result<TracksPage, String> {
        let filter = filter.unwrap_or_default();
        let tracks = self
            .track_repo
            .find_all(filter.clone())
            .await
            .map_err(|e| format!("Failed to fetch tracks: {e}"))?;
        let total = self
            .track_repo
            .count_filtered(filter.clone())
            .await
            .unwrap_or(0) as usize;

        Ok(TracksPage {
            tracks,
            total,
            offset: filter.offset.unwrap_or(0) as usize,
            limit: filter.limit.unwrap_or(50) as usize,
        })
    }

    /// Get a single track by id.
    pub async fn get_track(&self, id: Uuid) -> Result<Option<Track>, String> {
        self.track_repo
            .find_by_id(id)
            .await
            .map_err(|e| format!("Failed to fetch track: {e}"))
    }

    /// Update track metadata in SQLite and, when the file exists on disk, in
    /// the audio container tags.
    pub async fn update_track_metadata(
        &self,
        id: Uuid,
        update: TrackMetadataUpdate,
    ) -> Result<Track, String> {
        let mut track = self
            .track_repo
            .find_by_id(id)
            .await
            .map_err(|e| format!("Failed to fetch track: {e}"))?
            .ok_or_else(|| format!("Track not found: {id}"))?;

        apply_metadata_update(&mut track, update);

        let path = Path::new(&track.file_path);
        if path.is_file() {
            let year_u32 = track
                .year
                .and_then(|y| if y > 0 { Some(y as u32) } else { None });
            if let Err(e) = crate::infrastructure::filesystem::metadata::write_metadata(
                path,
                &track.title,
                track.artist.as_deref().unwrap_or(""),
                track.album.as_deref().unwrap_or(""),
                track.genre.as_deref(),
                year_u32,
                track.track_number,
            ) {
                warn!(
                    path = %track.file_path,
                    error = %e,
                    "Failed to write metadata tags to audio file; continuing with DB update"
                );
            }
        }

        self.track_repo
            .update(&track)
            .await
            .map_err(|e| format!("Failed to update track: {e}"))?;
        Ok(track)
    }

    /// Delete tracks by id.
    pub async fn delete_tracks(&self, ids: Vec<Uuid>) -> Result<u32, String> {
        let count = ids.len() as u32;
        self.track_repo
            .delete_many(ids)
            .await
            .map_err(|e| format!("Failed to delete tracks: {e}"))?;
        Ok(count)
    }

    /// Set favorite status for a track.
    pub async fn set_track_favorite(&self, id: &str, favorite: bool) -> Result<(), String> {
        self.track_repo
            .set_favorite(id, favorite)
            .await
            .map_err(|e| format!("Failed to set favorite: {e}"))
    }

    /// Default scan paths for the current platform and app data directory.
    pub fn default_scan_paths(&self) -> Vec<PathBuf> {
        default_scan_paths(&self.app_data_dir)
    }

    /// Scan library paths (or platform defaults when `paths` is `None`).
    ///
    /// On Android the default scan also queries system MediaStore; targeted
    /// scans remain sandboxed.
    pub async fn scan_library<F>(
        &self,
        paths: Option<Vec<String>>,
        progress_callback: Option<F>,
    ) -> Result<ScanSummary, String>
    where
        F: FnMut(ScanProgress) + Send + 'static,
    {
        let is_default = paths.is_none();
        let scan_paths: Vec<PathBuf> = match paths {
            Some(paths) => paths.into_iter().map(PathBuf::from).collect(),
            None => self.default_scan_paths(),
        };
        #[cfg(not(target_os = "android"))]
        let _ = is_default;

        #[cfg(target_os = "android")]
        {
            let scanner = crate::infrastructure::filesystem::AndroidScanner::new();
            scanner
                .scan_library_paths_with_progress(
                    &scan_paths,
                    self.track_repo.clone(),
                    progress_callback,
                    is_default,
                )
                .await
                .map_err(|e| format!("Scan failed: {e}"))
        }

        #[cfg(not(target_os = "android"))]
        {
            let scanner = crate::infrastructure::filesystem::DesktopScanner::default_audio();
            scanner
                .scan_library_paths_with_progress(
                    &scan_paths,
                    self.track_repo.clone(),
                    progress_callback,
                )
                .await
                .map_err(|e| format!("Scan failed: {e}"))
        }
    }

    /// Ingest an audio file from raw bytes or base64 into sandboxed storage.
    pub async fn import_audio_file(
        &self,
        name: &str,
        data: Option<Vec<u8>>,
        data_base64: Option<String>,
    ) -> Result<Track, String> {
        let bytes = decode_import_payload(data, data_base64)?;
        let scanner = crate::infrastructure::filesystem::AndroidScanner::new();
        let music_dir = self.music_dir();
        let track = scanner
            .ingest_buffer(name, &bytes, &music_dir, &self.track_repo)
            .await
            .map_err(|e| {
                error!(name = %name, error = %e, "Failed to ingest audio track");
                e.to_string()
            })?;
        info!(
            id = %track.id,
            title = %track.title,
            "Imported audio track"
        );
        Ok(track)
    }

    /// Read a local artwork image (or fetch `sync-art://` artwork) and return
    /// it as a `data:` URI.
    pub async fn media_data_url(&self, path: String) -> Result<String, String> {
        let path = if let Some(track_id) = path.strip_prefix("sync-art://") {
            let sync_service = self
                .sync_service
                .as_ref()
                .ok_or_else(|| "Sync service not available".to_string())?;
            let cache_dir =
                crate::infrastructure::filesystem::MetadataExtractor::artwork_cache_dir();
            let _ = tokio::fs::create_dir_all(&cache_dir).await;
            sync_service
                .fetch_artwork_for_track(track_id, &cache_dir)
                .await
                .map_err(|e| format!("Failed to fetch remote artwork: {e}"))?
                .to_string_lossy()
                .to_string()
        } else {
            path
        };

        let (clean_path, extension) = sanitized_path_and_extension(&path);
        let mime = image_mime_for_extension(&extension).ok_or_else(|| {
            format!(
                "Unsupported image extension '{extension}': allowed extensions are jpg, jpeg, png, webp"
            )
        })?;

        let canonical = tokio::fs::canonicalize(&clean_path)
            .await
            .map_err(|e| format!("Invalid image path: {e}"))?;

        let roots = self.artwork_roots().await;
        if !path_within_roots(&canonical, &roots) {
            warn!(path = %clean_path, "Blocked artwork read outside managed library roots");
            return Err("Image path is outside the app's managed library folders".to_string());
        }

        let metadata = tokio::fs::metadata(&canonical)
            .await
            .map_err(|e| format!("Failed to stat image: {e}"))?;
        if !metadata.is_file() {
            return Err("Requested image path is not a regular file".to_string());
        }
        if metadata.len() > MEDIA_DATA_URL_MAX_BYTES {
            return Err(format!(
                "Image exceeds the {} MB limit",
                MEDIA_DATA_URL_MAX_BYTES / (1024 * 1024)
            ));
        }

        let bytes = tokio::fs::read(&canonical)
            .await
            .map_err(|e| format!("Failed to read image: {e}"))?;
        let encoded = base64::engine::general_purpose::STANDARD.encode(bytes);
        Ok(format!("data:{mime};base64,{encoded}"))
    }

    async fn artwork_roots(&self) -> Vec<PathBuf> {
        let mut roots: Vec<PathBuf> = vec![self.app_data_dir.clone()];
        if let Some(cache) = &self.app_cache_dir {
            roots.push(cache.clone());
        }
        roots.push(crate::infrastructure::filesystem::MetadataExtractor::artwork_cache_dir());
        if let Some(cache) = dirs::cache_dir() {
            roots.push(cache);
        }
        if let Some(music) = dirs::audio_dir() {
            roots.push(music);
        }
        if let Some(download) = dirs::download_dir() {
            roots.push(download);
        }
        #[cfg(target_os = "android")]
        {
            roots.push(PathBuf::from("/storage/emulated/0"));
            roots.push(PathBuf::from("/sdcard"));
        }

        let mut canonical_roots = Vec::with_capacity(roots.len());
        for root in roots {
            if let Ok(canonical_root) = tokio::fs::canonicalize(&root).await {
                canonical_roots.push(canonical_root);
            }
        }
        canonical_roots
    }
}

/// Compute default scan paths for the current platform.
pub fn default_scan_paths(app_data_dir: &Path) -> Vec<PathBuf> {
    let mut paths = Vec::new();

    #[cfg(not(target_os = "android"))]
    {
        if let Some(music) = dirs::audio_dir() {
            if music.exists() {
                paths.push(music);
            }
        }
        if let Some(download) = dirs::download_dir() {
            if download.exists() {
                paths.push(download);
            }
        }
    }

    let music_dir = app_data_dir.join("music");
    if music_dir.exists() {
        paths.push(music_dir);
    }
    let download_dir = app_data_dir.join("downloads");
    if download_dir.exists() {
        paths.push(download_dir);
    }

    if paths.is_empty() {
        paths.push(app_data_dir.to_path_buf());
    }
    paths
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::models::{AudioFormat, Track};
    use crate::infrastructure::database::repositories::SqliteTrackRepository;

    fn temp_db() -> (Arc<Database>, PathBuf) {
        let path = std::env::temp_dir().join(format!("auralis_app_lib_{}.db", Uuid::new_v4()));
        let db = Database::new(&path).expect("db");
        db.run_migrations().expect("migrations");
        (Arc::new(db), path)
    }

    #[test]
    fn decode_import_prefers_bytes_and_decodes_base64() {
        let raw = decode_import_payload(Some(vec![1, 2, 3]), Some("ignored".into())).unwrap();
        assert_eq!(raw, vec![1, 2, 3]);

        let encoded = base64::engine::general_purpose::STANDARD.encode(b"hello");
        let decoded = decode_import_payload(None, Some(format!("  {encoded}\n"))).unwrap();
        assert_eq!(decoded, b"hello");

        assert!(decode_import_payload(None, Some("not base64".into())).is_err());
        assert!(decode_import_payload(None, None).is_err());
    }

    #[test]
    fn image_extension_and_path_sanitization() {
        assert_eq!(image_mime_for_extension("JPG"), Some("image/jpeg"));
        assert_eq!(image_mime_for_extension("jpeg"), Some("image/jpeg"));
        assert_eq!(image_mime_for_extension("png"), Some("image/png"));
        assert_eq!(image_mime_for_extension("webp"), Some("image/webp"));
        assert_eq!(image_mime_for_extension("gif"), None);

        let (clean, ext) = sanitized_path_and_extension("/music/cover.JPG?sqp=abc");
        assert_eq!(clean, "/music/cover.JPG");
        assert_eq!(ext, "jpg");
    }

    #[test]
    fn path_within_roots_checks_prefix_and_requires_roots() {
        let roots = vec![PathBuf::from("/app/data"), PathBuf::from("/music")];
        assert!(path_within_roots(Path::new("/app/data/art/x.jpg"), &roots));
        assert!(path_within_roots(Path::new("/music/x.jpg"), &roots));
        assert!(!path_within_roots(Path::new("/app/data2/x.jpg"), &roots));
        assert!(!path_within_roots(Path::new("/etc/passwd"), &roots));
        assert!(!path_within_roots(Path::new("/music/x.jpg"), &[]));
    }

    #[test]
    fn metadata_update_only_touches_provided_fields() {
        let mut track = Track::new(
            "Old".to_string(),
            "/music/a.mp3".to_string(),
            120,
            AudioFormat::Mp3,
        );
        track.artist = Some("Artist".to_string());
        apply_metadata_update(
            &mut track,
            TrackMetadataUpdate {
                title: Some("New".to_string()),
                artist: None,
                album: Some("Album".to_string()),
                album_artist: None,
                genre: None,
                year: Some(2020),
                track_number: Some(3),
                disc_number: None,
            },
        );
        assert_eq!(track.title, "New");
        assert_eq!(track.artist.as_deref(), Some("Artist"));
        assert_eq!(track.album.as_deref(), Some("Album"));
        assert_eq!(track.year, Some(2020));
        assert_eq!(track.track_number, Some(3));
    }

    #[tokio::test]
    async fn tracks_crud_and_favorites_roundtrip() {
        let (db, db_path) = temp_db();
        let repo: Arc<dyn TrackRepository> = Arc::new(SqliteTrackRepository::new(db.clone()));
        let service = LibraryService::new(repo.clone(), PathBuf::from("/tmp/auralis-test"));

        let mut track = Track::new(
            "Song".to_string(),
            "/music/song.mp3".to_string(),
            180,
            AudioFormat::Mp3,
        );
        repo.insert(&track).await.unwrap();

        let page = service.get_tracks(None).await.unwrap();
        assert_eq!(page.tracks.len(), 1);
        assert_eq!(page.total, 1);

        service
            .set_track_favorite(&track.id.to_string(), true)
            .await
            .unwrap();
        let fetched = service.get_track(track.id).await.unwrap().unwrap();
        assert!(fetched.is_favorite);

        let updated = service
            .update_track_metadata(
                track.id,
                TrackMetadataUpdate {
                    title: Some("Renamed".to_string()),
                    artist: None,
                    album: None,
                    album_artist: None,
                    genre: None,
                    year: None,
                    track_number: None,
                    disc_number: None,
                },
            )
            .await
            .unwrap();
        assert_eq!(updated.title, "Renamed");

        track.title = "renamed".to_string();
        let deleted = service.delete_tracks(vec![track.id]).await.unwrap();
        assert_eq!(deleted, 1);
        assert!(service.get_track(track.id).await.unwrap().is_none());

        let _ = std::fs::remove_file(&db_path);
    }

    #[tokio::test]
    async fn import_audio_rejects_missing_payload() {
        let (db, db_path) = temp_db();
        let service = LibraryService::from_database(&db, PathBuf::from("/tmp/auralis-test"));
        let err = service
            .import_audio_file("song.mp3", None, None)
            .await
            .unwrap_err();
        assert!(err.contains("No audio data"));
        let _ = std::fs::remove_file(&db_path);
    }
}
