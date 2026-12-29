//! Tauri-free application service layer.
//!
//! Each module wraps domain repositories and infrastructure services behind a
//! reusable facade that can be driven by the native UI shell, tests, or the
//! legacy command handlers. No module here may reference a UI runtime type.

pub mod attestation;
pub mod downloads;
pub mod library;
pub mod playback;
pub mod playlists;
pub mod resolver;
pub mod settings;
pub mod sync;

pub use attestation::{cache_key_for_client, PoTokenService, DEFAULT_CLIENT_NAME};
pub use downloads::{
    build_stream_download, completion_candidates, validate_stream_url, DownloadOutcome,
    DownloadRequest, DownloadService, PlaylistDownloadRequest,
};
pub use library::{
    default_scan_paths, image_mime_for_extension, LibraryService, TracksPage,
    MEDIA_DATA_URL_MAX_BYTES,
};
pub use playback::{PlaybackProgress, PlaybackQueue, PlaybackService, SeekRequest};
pub use playlists::{
    CreatePlaylistRequest, PlaylistService, ReorderRequest, UpdatePlaylistRequest,
    SMART_FAVORITES_ID, SMART_FAVORITES_UUID, SMART_MOST_PLAYED_ID, SMART_MOST_PLAYED_UUID,
    SMART_RECENT_ID, SMART_RECENT_UUID,
};
pub use resolver::{
    extract_youtube_video_id, get_youtube_playlist, http_fetch, is_youtube_page_url,
    resolve_audio_url, resolve_youtube_track, search_audio, search_youtube, HttpFetchRequest,
    HttpFetchResponse,
};
pub use settings::{app_version, validate_settings, SettingsService};
pub use sync::{build_sync_service, CompletePairingRequest, SyncAppService};
