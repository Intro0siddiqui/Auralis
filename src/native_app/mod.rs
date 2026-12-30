//! Native Tauri-free Auralis v2 application shell powered by `aur-ui` + `z-graphics`.
//!
//! Wires the real Auralis domain and infrastructure layers (`Database`,
//! `SqliteTrackRepository`, `SqlitePlaylistRepository`, `SqliteSettingsRepository`,
//! `SqliteSyncRepository`, `PoTokenCache`, `PoTokenHarvester`, `AudioPlayer`,
//! `Downloader`, `DesktopScanner`, `Settings`, `Discovery`, `SyncService`)
//! directly to the AOT-compiled `auralis_shell.aui` view without any Tauri
//! runtime or WebView.

use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use aur_ui::atlas::FontAtlas;
use aur_ui::renderer::{MockBackend, ZGraphicsRenderer};
use aur_ui::runtime::{
    clamp_scroll_y, virtual_window, KeyEvent, RawHitEvent, TextInputState, TextMeasurer, UiFrame,
    UiInputState, NO_NODE,
};
use aur_ui::window::{ImeVisibilityTracker, WindowConfig, WindowEvent};
use tracing::{info, warn};
use uuid::Uuid;

use crate::application::attestation::{PoTokenService, DEFAULT_CLIENT_NAME};
use crate::application::downloads::{DownloadRequest, DownloadService};
use crate::application::resolver;
use crate::application::sync::{CompletePairingRequest, SyncAppService};
use crate::domain::models::{
    DownloadProgress, DownloadStatus, PairedDevice, PairingInfo, Playlist, RepeatMode, ScanSummary,
    Settings, SyncStatus, ThemeMode, Track, TrackFilter,
};
use crate::domain::repositories::{PlaylistRepository, TrackRepository};
use crate::domain::services::SyncService;
use crate::infrastructure::database::repositories::{
    SqlitePlaylistRepository, SqliteSettingsRepository, SqliteSyncRepository, SqliteTrackRepository,
};
use crate::infrastructure::database::Database;
use crate::infrastructure::filesystem::DesktopScanner;
#[cfg(target_os = "android")]
use crate::infrastructure::media::AndroidDownloadWebViewHost;
use crate::infrastructure::media::{
    AudioPlayer, DesktopDownloadWebViewHost, DownloadWebViewAvailability, DownloadWebViewHost,
    DownloadWebViewRequest, Downloader, HarvestedPoToken, PoTokenCache, PoTokenHarvester,
};
use crate::infrastructure::network::Discovery;

pub struct NavItem {
    pub id: u64,
    pub label: String,
}

pub struct PlaylistItem {
    pub id: u64,
    pub name: String,
}

#[derive(Clone)]
pub struct TrackRow {
    pub id: u64,
    pub track_uuid: Uuid,
    pub cover_tex: u32,
    pub title: String,
    pub artist: String,
    pub album: String,
    pub duration: String,
    pub duration_secs: u32,
    pub liked: bool,
    pub in_playlist: bool,
    pub can_move_up: bool,
    pub can_move_down: bool,
}

#[derive(Clone)]
pub struct DownloadRow {
    pub id: u64,
    pub download_uuid: Uuid,
    pub pause_btn_id: u64,
    pub cancel_btn_id: u64,
    pub title: String,
    pub status_label: String,
    pub progress_label: String,
    pub is_paused: bool,
}

#[derive(Clone)]
pub struct PairedDeviceRow {
    pub id: u64,
    pub device_uuid: Uuid,
    pub sync_btn_id: u64,
    pub unpair_btn_id: u64,
    pub name: String,
    pub status_label: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct YouTubeResultRow {
    pub id: u64,
    pub download_btn_id: u64,
    pub video_id: String,
    pub title: String,
    pub channel: String,
    pub duration: String,
    pub url: String,
}

/// Pure parsed item from `resolver::search_youtube` JSON.
#[derive(Clone, Debug, PartialEq, Eq)]
struct YouTubeSearchItem {
    video_id: String,
    title: String,
    channel: String,
    duration: String,
    url: String,
}

/// Classification of the top-bar input for the native download action.
#[derive(Clone, Debug, PartialEq, Eq)]
enum DownloadInput {
    YouTube { video_id: String, url: String },
    Direct { url: String, title: String },
    Rejected(String),
}

pub struct ShellView<'a> {
    pub nav_items: &'a [NavItem],
    pub active_nav: u64,
    pub playlists: &'a [PlaylistItem],
    pub active_playlist: u64,
    pub query: &'a str,
    pub search_focused: bool,
    pub status_banner: &'a str,
    pub section_title: &'a str,
    pub track_count_label: &'a str,
    pub downloads: &'a [DownloadRow],
    pub youtube_results: &'a [YouTubeResultRow],
    pub youtube_searching: bool,
    pub show_youtube_panel: bool,
    pub settings_theme_label: &'a str,
    pub settings_gapless: bool,
    pub settings_normalize: bool,
    pub settings_auto_import: bool,
    pub settings_system_downloads: bool,
    pub settings_scan_paths_label: &'a str,
    pub sync_status_label: &'a str,
    pub pairing_code: &'a str,
    pub pairing_ticket: &'a str,
    pub paired_devices: &'a [PairedDeviceRow],
    pub scroll_y: f32,
    pub top_spacer_h: f32,
    pub bottom_spacer_h: f32,
    pub visible_tracks: &'a [TrackRow],
    pub playing_track_id: u64,
    pub now_playing_cover_tex: u32,
    pub now_playing_title: &'a str,
    pub now_playing_artist: &'a str,
    pub now_playing_liked: bool,
    pub is_playing: bool,
    pub shuffle: bool,
    pub repeat: bool,
    pub progress: f32,
    pub elapsed_label: &'a str,
    pub duration_label: &'a str,
    pub volume: f32,
}

#[allow(dead_code)]
mod shell_ui {
    use super::ShellView;
    include!("ui/auralis_shell_gen.rs");
}

pub use shell_ui::{build_auralis_shell, dispatch_ui_event, UiEvent};

const TRACK_ROW_STRIDE: f32 = 60.0; // 56px row + 4px gap
const LIST_OVERSCAN: usize = 3;

const DOWNLOAD_POLL_INTERVAL: Duration = Duration::from_millis(300);
const SYNC_POLL_INTERVAL: Duration = Duration::from_millis(1000);
const TRACK_END_EPSILON: Duration = Duration::from_millis(350);
const TRACK_END_MIN_GUARD: Duration = Duration::from_millis(300);
const MAX_BACKGROUND_RESULTS_PER_TICK: usize = 128;

/// Work deferred behind the one-time lazy initialization of the Iroh P2P stack.
enum PendingSyncAction {
    Refresh,
    StartPairing,
    CompletePairing { pin: String, device_name: String },
    ConnectPeer { address: String },
    SyncDevice { device_uuid: Uuid, name: String },
    UnpairDevice { device_uuid: Uuid, name: String },
}

/// Why a background library scan was launched (drives the completion banner).
enum ScanOrigin {
    Manual,
    DownloadCompleted { title: String },
    DownloadRefresh,
}

/// Result of work performed off the UI thread and delivered back through `bg_rx`.
enum BgResult {
    DownloadQueued {
        title: String,
        result: Result<DownloadProgress, String>,
    },
    DownloadControlDone {
        error_prefix: &'static str,
        result: Result<(), String>,
    },
    DownloadsListed {
        downloads: Vec<DownloadProgress>,
    },
    PoTokenHarvestFinished {
        result: Result<HarvestedPoToken, String>,
    },
    YouTubeSearchFinished {
        query: String,
        result: Result<serde_json::Value, String>,
    },
    LibraryScanFinished {
        origin: ScanOrigin,
        result: Result<ScanSummary, String>,
    },
    SyncServiceReady {
        discovery: Discovery,
        service: Arc<SyncService>,
        start_error: Option<String>,
        init_error: Option<String>,
    },
    SyncStateRefreshed {
        devices: Vec<PairedDevice>,
        status: SyncStatus,
    },
    PairingStarted {
        result: Result<PairingInfo, String>,
    },
    PairingCompleted {
        pin: String,
        result: Result<PairedDevice, String>,
    },
    PeerConnected {
        address: String,
        result: Result<String, String>,
    },
    SyncDeviceFinished {
        device_name: String,
        result: Result<(), String>,
    },
    UnpairDeviceFinished {
        device_name: String,
        result: Result<(), String>,
    },
    AutoAdvanced {
        result: Result<Option<Track>, String>,
    },
}

/// Summary of one rendered frame of the native Auralis shell.
#[derive(Debug, Clone, Copy)]
pub struct FrameStats {
    pub visible_rows: usize,
    pub total_filtered_rows: usize,
    pub events_dispatched: usize,
}

/// Real Auralis native backend + `aur-ui` shell controller (zero Tauri dependencies).
pub struct NativeAuralisApp {
    rt: tokio::runtime::Runtime,
    db: Arc<Database>,
    track_repo: Arc<SqliteTrackRepository>,
    playlist_repo: SqlitePlaylistRepository,
    settings_repo: Arc<SqliteSettingsRepository>,
    sync_repo: Arc<SqliteSyncRepository>,
    po_token_cache: PoTokenCache,
    po_token_harvester: Arc<PoTokenHarvester>,
    po_token_service: PoTokenService,
    downloader: Downloader,
    download_service: DownloadService,
    download_webview_host: Arc<dyn DownloadWebViewHost>,
    player: Option<Arc<AudioPlayer>>,
    discovery: Option<Discovery>,
    sync_service: Option<Arc<SyncService>>,
    settings: Settings,
    config_path: PathBuf,
    data_dir: PathBuf,

    // Live UI state hydrated from SQLite + AudioPlayer + Downloader + SyncService
    nav_items: Vec<NavItem>,
    active_nav: u64,
    playlists: Vec<Playlist>,
    playlist_items: Vec<PlaylistItem>,
    active_playlist: u64,
    tracks: Vec<Track>,
    catalog: Vec<TrackRow>,
    downloads: Vec<DownloadRow>,
    youtube_results: Vec<YouTubeResultRow>,
    youtube_search_in_flight: bool,
    paired_devices: Vec<PairedDeviceRow>,
    sync_status_label: String,
    pairing_code: String,
    pairing_ticket: String,
    pairing_pin: String,
    status_banner: String,
    search: TextInputState,
    search_focused: bool,
    scroll_y: f32,
    playing_track_id: u64,
    is_playing: bool,
    shuffle: bool,
    repeat_mode: RepeatMode,
    progress: f32,
    volume: f32,
    input: UiInputState,
    hits: Vec<RawHitEvent>,
    events_dispatched: usize,
    ime: ImeVisibilityTracker,

    // Background task bridge + periodic tick state
    bg_tx: tokio::sync::mpsc::UnboundedSender<BgResult>,
    bg_rx: tokio::sync::mpsc::UnboundedReceiver<BgResult>,
    scan_in_progress: bool,
    pending_post_download_scan: bool,
    download_activity_active: bool,
    downloads_refresh_in_flight: bool,
    downloads_refresh_announce: bool,
    last_download_statuses: HashMap<Uuid, DownloadStatus>,
    last_downloads_poll: Instant,
    sync_init_in_progress: bool,
    sync_refresh_in_flight: bool,
    sync_refresh_announce: bool,
    pending_sync_actions: VecDeque<PendingSyncAction>,
    last_sync_poll: Instant,
    auto_advance_in_flight: bool,
    player_was_playing: bool,
    playback_position_secs: f64,
    playback_duration_secs: f64,
}

fn classify_download_input(raw: &str) -> DownloadInput {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return DownloadInput::Rejected(
            "Paste a direct https:// audio URL or YouTube link in the top bar first".into(),
        );
    }
    if resolver::is_youtube_page_url(trimmed) {
        return match resolver::extract_youtube_video_id(trimmed) {
            Some(video_id) => DownloadInput::YouTube {
                url: format!("https://www.youtube.com/watch?v={video_id}"),
                video_id,
            },
            None => DownloadInput::Rejected(
                "YouTube URL does not contain a video id (playlists are not supported here yet)"
                    .into(),
            ),
        };
    }
    if trimmed.starts_with("https://") {
        let title = trimmed
            .rsplit('/')
            .next()
            .filter(|s| !s.is_empty())
            .unwrap_or("Audio Download")
            .to_string();
        return DownloadInput::Direct {
            url: trimmed.to_string(),
            title,
        };
    }
    if trimmed.starts_with("http://") {
        return DownloadInput::Rejected(
            "Only secure HTTPS URLs are supported (http:// is not allowed)".into(),
        );
    }
    DownloadInput::Rejected(
        "Paste a direct https:// audio URL or YouTube link in the top bar first".into(),
    )
}

fn build_youtube_download_request(url: String) -> DownloadRequest {
    DownloadRequest {
        url,
        title: String::new(),
        artist: None,
        album: None,
        platform: Some("youtube".into()),
        format: None,
        ext: None,
        total_bytes: None,
        thumbnail: None,
        headers: None,
        expected_duration_secs: None,
    }
}

fn parse_youtube_search_results(
    value: &serde_json::Value,
) -> Result<Vec<YouTubeSearchItem>, String> {
    let array = value
        .as_array()
        .ok_or_else(|| "YouTube search response was not a JSON array".to_string())?;
    let mut items = Vec::new();
    for entry in array {
        let Some(id) = entry.get("id").and_then(|v| v.as_str()) else {
            continue;
        };
        let id = id.trim();
        if id.is_empty() {
            continue;
        }
        let title = entry
            .get("title")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("Unknown")
            .to_string();
        let channel = entry
            .get("channel")
            .or_else(|| entry.get("author"))
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("YouTube")
            .to_string();
        let duration_secs = entry
            .get("duration")
            .and_then(|v| v.as_u64())
            .or_else(|| {
                entry
                    .get("duration")
                    .and_then(|v| v.as_str())
                    .and_then(|s| s.parse::<u64>().ok())
            })
            .unwrap_or(0);
        let duration = entry
            .get("duration_text")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| {
                if duration_secs > 0 {
                    format!("{}:{:02}", duration_secs / 60, duration_secs % 60)
                } else {
                    String::new()
                }
            });
        let url = entry
            .get("url")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| format!("https://www.youtube.com/watch?v={id}"));
        items.push(YouTubeSearchItem {
            video_id: id.to_string(),
            title,
            channel,
            duration,
            url,
        });
    }
    Ok(items)
}

fn truncate_ui_text(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_string();
    }
    let mut out: String = text.chars().take(max_chars).collect();
    out.push('…');
    out
}

impl NativeAuralisApp {
    /// Resolve the default platform app data directory (no Tauri `PathResolver` needed).
    pub fn default_data_dir() -> PathBuf {
        dirs::data_local_dir()
            .unwrap_or_else(|| PathBuf::from("."))
            .join("auralis")
    }

    /// Initialize Auralis native backend services against `data_dir`.
    pub fn new(data_dir: impl AsRef<Path>) -> Result<Self, Box<dyn std::error::Error>> {
        let _ = rustls::crypto::ring::default_provider().install_default();

        let data_dir = data_dir.as_ref().to_path_buf();
        std::fs::create_dir_all(&data_dir)?;

        let rt = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()?;

        let db_path = data_dir.join("auralis.db");
        let db = Arc::new(
            Database::new(&db_path).map_err(|e| format!("Failed to open database: {e:?}"))?,
        );
        db.run_migrations()
            .map_err(|e| format!("Failed to run migrations: {e:?}"))?;

        let art_cache = data_dir.join("artwork");
        let _ = std::fs::create_dir_all(&art_cache);
        crate::infrastructure::filesystem::MetadataExtractor::set_artwork_cache_dir(art_cache);

        let po_token_cache = PoTokenCache::from_database(&db)
            .map_err(|e| format!("Failed to initialize PO-token cache: {e}"))?;
        let _ = po_token_cache.prune_expired();
        let po_token_harvester = Arc::new(PoTokenHarvester::new(po_token_cache.clone()));

        let download_dir = data_dir.join("downloads");
        std::fs::create_dir_all(&download_dir)?;
        let downloader = Downloader::new(download_dir.clone());

        let config_path = data_dir.join("settings.toml");
        let settings = Settings::load_from_path(&config_path).unwrap_or_default();
        let volume = settings.audio.volume.clamp(0.0, 1.0);

        let player = match AudioPlayer::new() {
            Ok(p) => {
                let p_arc = Arc::new(p);
                let _ = rt.block_on(p_arc.set_volume(volume));
                crate::infrastructure::media::background_service::attach_player(p_arc.clone());
                Some(p_arc)
            }
            Err(e) => {
                warn!(error = %e, "Audio output device unavailable; running in silent/headless audio mode");
                None
            }
        };

        let track_repo = Arc::new(SqliteTrackRepository::new(db.clone()));
        let playlist_repo = SqlitePlaylistRepository::new(db.clone());
        let settings_repo = Arc::new(SqliteSettingsRepository::new(db.clone()));
        let sync_repo = Arc::new(SqliteSyncRepository::new(db.clone()));

        let po_token_service = PoTokenService::from_harvester((*po_token_harvester).clone());
        let download_service = DownloadService::new(downloader.clone(), download_dir.clone())
            .with_app_data_dir(data_dir.clone())
            .with_track_repo(track_repo.clone());

        #[cfg(target_os = "android")]
        let download_webview_host: Arc<dyn DownloadWebViewHost> = {
            #[cfg(not(feature = "tauri-ui"))]
            {
                Arc::new(AndroidDownloadWebViewHost::new(
                    (*po_token_harvester).clone(),
                ))
            }
            #[cfg(feature = "tauri-ui")]
            {
                Arc::new(
                    crate::infrastructure::media::UnavailableDownloadWebViewHost::new(
                        "Android PO-token harvest requires the Tauri app handle in a tauri-ui build",
                    ),
                )
            }
        };
        #[cfg(not(target_os = "android"))]
        let download_webview_host: Arc<dyn DownloadWebViewHost> =
            Arc::new(DesktopDownloadWebViewHost::new());

        let nav_items = vec![
            NavItem {
                id: 1,
                label: "Home".into(),
            },
            NavItem {
                id: 2,
                label: "Search".into(),
            },
            NavItem {
                id: 3,
                label: "Library".into(),
            },
            NavItem {
                id: 4,
                label: "Downloads".into(),
            },
            NavItem {
                id: 5,
                label: "Settings".into(),
            },
            NavItem {
                id: 6,
                label: "Sync".into(),
            },
        ];

        let (bg_tx, bg_rx) = tokio::sync::mpsc::unbounded_channel();
        let now = Instant::now();

        let mut app = Self {
            rt,
            db,
            track_repo,
            playlist_repo,
            settings_repo,
            sync_repo,
            po_token_cache,
            po_token_harvester,
            po_token_service,
            downloader,
            download_service,
            download_webview_host,
            player,
            discovery: None,
            sync_service: None,
            settings,
            config_path,
            data_dir,
            nav_items,
            active_nav: 3, // Library
            playlists: Vec::new(),
            playlist_items: Vec::new(),
            active_playlist: 0,
            tracks: Vec::new(),
            catalog: Vec::new(),
            downloads: Vec::new(),
            youtube_results: Vec::new(),
            youtube_search_in_flight: false,
            paired_devices: Vec::new(),
            sync_status_label: "Iroh P2P idle — open Sync or click Start Pairing".into(),
            pairing_code: String::new(),
            pairing_ticket: String::new(),
            pairing_pin: String::new(),
            status_banner: String::new(),
            search: TextInputState::new(
                "Search library, enter playlist name, or paste audio URL...",
            ),
            search_focused: false,
            scroll_y: 0.0,
            playing_track_id: 0,
            is_playing: false,
            shuffle: false,
            repeat_mode: RepeatMode::Off,
            progress: 0.0,
            volume,
            input: UiInputState::default(),
            hits: Vec::new(),
            events_dispatched: 0,
            ime: ImeVisibilityTracker::new(),
            bg_tx,
            bg_rx,
            scan_in_progress: false,
            pending_post_download_scan: false,
            download_activity_active: false,
            downloads_refresh_in_flight: false,
            downloads_refresh_announce: false,
            last_download_statuses: HashMap::new(),
            last_downloads_poll: now.checked_sub(DOWNLOAD_POLL_INTERVAL).unwrap_or(now),
            sync_init_in_progress: false,
            sync_refresh_in_flight: false,
            sync_refresh_announce: false,
            pending_sync_actions: VecDeque::new(),
            last_sync_poll: now.checked_sub(SYNC_POLL_INTERVAL).unwrap_or(now),
            auto_advance_in_flight: false,
            player_was_playing: false,
            playback_position_secs: 0.0,
            playback_duration_secs: 0.0,
        };

        app.reload_from_db();
        Ok(app)
    }

    /// Reload tracks and playlists from SQLite into the UI view model.
    pub fn reload_from_db(&mut self) {
        let tracks = self
            .rt
            .block_on(self.track_repo.find_all(TrackFilter::default()))
            .unwrap_or_default();

        let playlists = self
            .rt
            .block_on(self.playlist_repo.find_all())
            .unwrap_or_default();

        self.catalog = tracks
            .iter()
            .enumerate()
            .map(|(idx, t)| {
                let dur = t.duration_secs;
                TrackRow {
                    id: (idx as u64) + 1,
                    track_uuid: t.id,
                    cover_tex: 0,
                    title: t.title.clone(),
                    artist: t.artist.clone().unwrap_or_else(|| "Unknown Artist".into()),
                    album: t.album.clone().unwrap_or_else(|| "Unknown Album".into()),
                    duration: format_mmss(dur),
                    duration_secs: dur,
                    liked: t.is_favorite,
                    in_playlist: false,
                    can_move_up: false,
                    can_move_down: false,
                }
            })
            .collect();
        self.tracks = tracks;

        self.playlist_items = playlists
            .iter()
            .enumerate()
            .map(|(idx, p)| PlaylistItem {
                id: 100 + (idx as u64) + 1,
                name: p.name.clone(),
            })
            .collect();
        self.playlists = playlists;

        if self.active_playlist >= 101 {
            let pidx = (self.active_playlist - 101) as usize;
            if pidx >= self.playlists.len() {
                self.active_playlist = 0;
            }
        }

        if self.playing_track_id == 0 {
            if let Some(first) = self.catalog.first() {
                self.playing_track_id = first.id;
            }
        }
    }

    /// Schedule an asynchronous refresh of active download rows.
    ///
    /// Never blocks the UI thread; results arrive through the background channel
    /// and are applied on the next [`Self::tick`] / frame.
    pub fn refresh_downloads(&mut self) {
        self.request_downloads_refresh(false);
    }

    fn request_downloads_refresh(&mut self, announce: bool) {
        if announce {
            self.downloads_refresh_announce = true;
        }
        if self.downloads_refresh_in_flight {
            return;
        }
        self.downloads_refresh_in_flight = true;
        let tx = self.bg_tx.clone();
        let service = self.download_service.clone();
        self.rt.spawn(async move {
            let downloads = service.list_active().await;
            let _ = tx.send(BgResult::DownloadsListed { downloads });
        });
    }

    /// Apply a fresh download list to the view model, returning whether any
    /// download reached `Completed` in this update.
    fn apply_downloads_list(&mut self, downloads: Vec<DownloadProgress>) -> bool {
        let mut completed_titles = Vec::new();
        let mut failed_messages = Vec::new();
        let mut activity = false;
        for d in &downloads {
            let prev = self.last_download_statuses.insert(d.id, d.status);
            if d.status == DownloadStatus::Completed && prev != Some(DownloadStatus::Completed) {
                completed_titles.push(d.title.clone());
            }
            if d.status == DownloadStatus::Failed && prev != Some(DownloadStatus::Failed) {
                let reason = d
                    .error
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("unknown error");
                failed_messages.push((d.title.clone(), truncate_ui_text(reason, 180)));
            }
            activity |= !matches!(
                d.status,
                DownloadStatus::Completed | DownloadStatus::Failed | DownloadStatus::Cancelled
            );
        }
        self.download_activity_active = activity;
        self.downloads = downloads
            .into_iter()
            .enumerate()
            .map(|(idx, d)| {
                let id = 10_000 + (idx as u64) + 1;
                let pct = (d.progress.clamp(0.0, 1.0) * 100.0).round() as u32;
                let mut status_label = format!("{} · {}", d.platform, d.status);
                if d.status == DownloadStatus::Failed {
                    if let Some(err) = d.error.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                        status_label.push_str(" — ");
                        status_label.push_str(&truncate_ui_text(err, 120));
                    }
                }
                DownloadRow {
                    id,
                    download_uuid: d.id,
                    pause_btn_id: 20_000 + (idx as u64) + 1,
                    cancel_btn_id: 30_000 + (idx as u64) + 1,
                    title: d.title,
                    status_label,
                    progress_label: format!("{}%", pct),
                    is_paused: d.status == DownloadStatus::Paused,
                }
            })
            .collect();

        let completed_any = !completed_titles.is_empty();
        for title in completed_titles {
            self.on_download_completed(title);
        }
        if let Some((title, reason)) = failed_messages.last() {
            self.status_banner = format!("Download failed \"{title}\": {reason}");
        }
        completed_any
    }

    fn on_download_completed(&mut self, title: String) {
        self.reload_from_db();
        if self.settings.library.auto_import {
            self.status_banner = format!("Downloaded \"{title}\" — refreshing library...");
            let downloads_dir = self.data_dir.join("downloads");
            self.spawn_library_scan(vec![downloads_dir], ScanOrigin::DownloadCompleted { title });
        } else {
            self.status_banner = format!("Downloaded \"{title}\"");
        }
    }

    fn apply_youtube_search_result(
        &mut self,
        query: &str,
        result: Result<serde_json::Value, String>,
    ) {
        self.youtube_search_in_flight = false;
        match result {
            Ok(value) => match parse_youtube_search_results(&value) {
                Ok(items) => {
                    self.youtube_results = items
                        .into_iter()
                        .enumerate()
                        .map(|(idx, item)| YouTubeResultRow {
                            id: 70_000 + (idx as u64) + 1,
                            download_btn_id: 80_000 + (idx as u64) + 1,
                            video_id: item.video_id,
                            title: item.title,
                            channel: item.channel,
                            duration: item.duration,
                            url: item.url,
                        })
                        .collect();
                    self.status_banner = format!(
                        "Found {} YouTube results for \"{}\"",
                        self.youtube_results.len(),
                        query
                    );
                }
                Err(e) => {
                    self.youtube_results.clear();
                    self.status_banner = format!("YouTube search failed: {e}");
                }
            },
            Err(e) => {
                self.youtube_results.clear();
                self.status_banner = format!("YouTube search failed: {e}");
            }
        }
    }

    fn spawn_download_request(&mut self, request: DownloadRequest, display_title: String) {
        self.download_activity_active = true;
        self.status_banner = format!("Starting download \"{display_title}\"...");
        let tx = self.bg_tx.clone();
        let service = self.download_service.clone();
        #[cfg(not(feature = "tauri-ui"))]
        let po_token_service = self.po_token_service.clone();
        self.rt.spawn(async move {
            #[cfg(not(feature = "tauri-ui"))]
            let result = service
                .start_download(request, Some(&po_token_service), &())
                .await;
            #[cfg(feature = "tauri-ui")]
            let result = service.start_download_without_po_tokens(request).await;
            let _ = tx.send(BgResult::DownloadQueued {
                title: display_title,
                result,
            });
        });
    }

    fn spawn_po_token_harvest(&mut self) {
        let raw = self.search.text.trim().to_string();
        let candidate = if !raw.is_empty()
            && DownloadWebViewRequest::for_url(raw.clone())
                .resolve_video_id()
                .is_ok()
        {
            raw
        } else if let Some(first) = self.youtube_results.first() {
            first.url.clone()
        } else if !raw.is_empty() {
            raw
        } else {
            self.status_banner =
                "Paste a YouTube URL or video ID in the top bar first to harvest a PO token".into();
            return;
        };

        let request = DownloadWebViewRequest::for_url(candidate);
        if let Err(err) = request.resolve_video_id() {
            self.status_banner = format!("PO-token harvest target invalid: {err}");
            return;
        }
        if let DownloadWebViewAvailability::Unavailable(reason) =
            self.download_webview_host.availability()
        {
            self.status_banner = format!("PO-token harvest unavailable: {reason}");
            return;
        }

        self.status_banner = "Harvesting PO token via hidden WebView...".into();
        let tx = self.bg_tx.clone();
        let host = self.download_webview_host.clone();
        let po_token_service = self.po_token_service.clone();
        self.rt.spawn(async move {
            let result = match host.harvest_po_token(&request).await {
                Ok(token) => {
                    let _ = po_token_service.record_harvested_token(token.clone());
                    match po_token_service.cache_harvested_token(&token, DEFAULT_CLIENT_NAME) {
                        Ok(_) => Ok(token),
                        Err(e) => Err(e),
                    }
                }
                Err(e) => Err(e.to_string()),
            };
            let _ = tx.send(BgResult::PoTokenHarvestFinished { result });
        });
    }

    fn spawn_library_scan(&mut self, paths: Vec<PathBuf>, origin: ScanOrigin) {
        if self.scan_in_progress {
            if matches!(&origin, ScanOrigin::DownloadCompleted { .. }) {
                self.pending_post_download_scan = true;
            }
            return;
        }
        self.scan_in_progress = true;
        if matches!(&origin, ScanOrigin::Manual) {
            self.status_banner = "Scanning library...".into();
        }
        let tx = self.bg_tx.clone();
        let repo = self.track_repo.clone();
        self.rt.spawn(async move {
            let scanner = DesktopScanner::default_audio();
            let result = scanner
                .scan_library_paths(&paths, repo)
                .await
                .map_err(|e| e.to_string());
            let _ = tx.send(BgResult::LibraryScanFinished { origin, result });
        });
    }

    fn finish_library_scan(&mut self, origin: ScanOrigin, result: Result<ScanSummary, String>) {
        self.scan_in_progress = false;
        match result {
            Ok(summary) => {
                self.reload_from_db();
                match origin {
                    ScanOrigin::Manual => {
                        self.status_banner = format!(
                            "Library scan complete: {} added, {} updated, {} removed",
                            summary.tracks_added, summary.tracks_updated, summary.tracks_removed
                        );
                    }
                    ScanOrigin::DownloadCompleted { title } => {
                        self.status_banner = format!(
                            "Downloaded \"{title}\" — library scan complete: {} added, {} updated",
                            summary.tracks_added, summary.tracks_updated
                        );
                    }
                    ScanOrigin::DownloadRefresh => {
                        self.status_banner = format!(
                            "Library refreshed: {} added, {} updated, {} removed",
                            summary.tracks_added, summary.tracks_updated, summary.tracks_removed
                        );
                    }
                }
            }
            Err(e) => {
                warn!(error = %e, "Library scan failed");
                match origin {
                    ScanOrigin::Manual => {
                        self.status_banner = format!("Library scan failed: {e}");
                    }
                    ScanOrigin::DownloadCompleted { title } => {
                        self.status_banner =
                            format!("Downloaded \"{title}\" — library refresh failed: {e}");
                    }
                    ScanOrigin::DownloadRefresh => {
                        self.status_banner = format!("Library refresh failed: {e}");
                    }
                }
            }
        }
        if self.pending_post_download_scan {
            self.pending_post_download_scan = false;
            let downloads_dir = self.data_dir.join("downloads");
            self.spawn_library_scan(vec![downloads_dir], ScanOrigin::DownloadRefresh);
        }
    }

    /// Lazily initialize the Iroh `Discovery` + `SyncService` stack off the UI thread.
    fn ensure_sync_service(&mut self) {
        if self.sync_service.is_some() || self.sync_init_in_progress {
            return;
        }
        self.sync_init_in_progress = true;
        self.sync_status_label = "Starting Iroh P2P networking...".into();
        let tx = self.bg_tx.clone();
        let db = self.db.clone();
        let settings_repo = self.settings_repo.clone();
        let sync_repo = self.sync_repo.clone();
        self.rt.spawn(async move {
            let secret_key = db.get_or_create_node_secret_key().ok();
            let port = 54521;
            let discovery = match secret_key {
                Some(key) => Discovery::with_secret_key(key, port),
                None => Discovery::new(port),
            };
            let start_error = match discovery.start().await {
                Ok(()) => None,
                Err(e) => {
                    warn!(error = %e, "Iroh P2P discovery start returned error; sync running in offline mode");
                    Some(e.to_string())
                }
            };
            let sync_engine = Arc::new(discovery.sync_engine());
            let service = Arc::new(SyncService::new(settings_repo, sync_repo, sync_engine));
            let init_error = match service.init().await {
                Ok(()) => None,
                Err(e) => {
                    warn!(error = %e, "SyncService::init failed");
                    Some(e.to_string())
                }
            };
            let _ = tx.send(BgResult::SyncServiceReady {
                discovery,
                service,
                start_error,
                init_error,
            });
        });
    }

    /// Schedule an asynchronous refresh of paired devices and sync status.
    pub fn refresh_sync(&mut self) {
        self.request_sync_refresh(false);
    }

    fn request_sync_refresh(&mut self, announce: bool) {
        if announce {
            self.sync_refresh_announce = true;
        }
        self.ensure_sync_service();
        let Some(service) = self.sync_service.clone() else {
            if !self
                .pending_sync_actions
                .iter()
                .any(|a| matches!(a, PendingSyncAction::Refresh))
            {
                self.pending_sync_actions
                    .push_back(PendingSyncAction::Refresh);
            }
            return;
        };
        if self.sync_refresh_in_flight {
            return;
        }
        self.sync_refresh_in_flight = true;
        self.last_sync_poll = Instant::now();
        let tx = self.bg_tx.clone();
        self.rt.spawn(async move {
            let devices = service.get_paired_devices().await;
            let status = service.get_sync_status().await;
            let _ = tx.send(BgResult::SyncStateRefreshed { devices, status });
        });
    }

    fn apply_sync_state(&mut self, devices: Vec<PairedDevice>, status: SyncStatus) {
        self.sync_refresh_in_flight = false;
        self.sync_status_label = format!(
            "{} · {} connected · {} pending changes",
            if status.is_syncing {
                "Syncing"
            } else {
                "Ready"
            },
            status.connected_devices,
            status.pending_changes
        );
        self.paired_devices = devices
            .into_iter()
            .enumerate()
            .map(|(idx, dev)| {
                let id = 40_000 + (idx as u64) + 1;
                PairedDeviceRow {
                    id,
                    device_uuid: dev.id,
                    sync_btn_id: 50_000 + (idx as u64) + 1,
                    unpair_btn_id: 60_000 + (idx as u64) + 1,
                    name: dev.name,
                    status_label: format!("{} · {}", dev.device_type, dev.status),
                }
            })
            .collect();
        if self.sync_refresh_announce {
            self.sync_refresh_announce = false;
            self.status_banner = format!(
                "Sync refreshed ({} paired devices)",
                self.paired_devices.len()
            );
        }
    }

    fn spawn_start_pairing(&mut self) {
        self.ensure_sync_service();
        let Some(service) = self.sync_service.clone() else {
            if !self
                .pending_sync_actions
                .iter()
                .any(|a| matches!(a, PendingSyncAction::StartPairing))
            {
                self.pending_sync_actions
                    .push_back(PendingSyncAction::StartPairing);
            }
            return;
        };
        let tx = self.bg_tx.clone();
        self.status_banner = "Starting pairing session...".into();
        self.rt.spawn(async move {
            let result = service.start_pairing().await.map_err(|e| e.to_string());
            let _ = tx.send(BgResult::PairingStarted { result });
        });
    }

    fn spawn_complete_pairing(&mut self, pin: String, device_name: String) {
        self.ensure_sync_service();
        let Some(service) = self.sync_service.clone() else {
            if !self.pending_sync_actions.iter().any(|a| {
                matches!(a, PendingSyncAction::CompletePairing { pin: queued, .. } if *queued == pin)
            }) {
                self.pending_sync_actions
                    .push_back(PendingSyncAction::CompletePairing {
                        pin: pin.clone(),
                        device_name,
                    });
            }
            return;
        };
        let tx = self.bg_tx.clone();
        let app_service = SyncAppService::new(service, self.data_dir.clone());
        self.status_banner = "Completing pairing with PIN...".into();
        self.rt.spawn(async move {
            let result = app_service
                .complete_pairing(CompletePairingRequest {
                    pin: pin.clone(),
                    device_name,
                })
                .await;
            let _ = tx.send(BgResult::PairingCompleted { pin, result });
        });
    }

    fn spawn_connect_peer(&mut self, address: String) {
        self.ensure_sync_service();
        let Some(service) = self.sync_service.clone() else {
            if !self.pending_sync_actions.iter().any(|a| {
                matches!(a, PendingSyncAction::ConnectPeer { address: queued } if *queued == address)
            }) {
                self.pending_sync_actions
                    .push_back(PendingSyncAction::ConnectPeer {
                        address: address.clone(),
                    });
            }
            return;
        };
        let tx = self.bg_tx.clone();
        let app_service = SyncAppService::new(service, self.data_dir.clone());
        self.status_banner = format!("Connecting to peer {address}...");
        self.rt.spawn(async move {
            let result = app_service.connect_peer_address(&address).await;
            let _ = tx.send(BgResult::PeerConnected { address, result });
        });
    }

    fn spawn_sync_device(&mut self, device_uuid: Uuid, name: String) {
        self.ensure_sync_service();
        let Some(service) = self.sync_service.clone() else {
            if !self.pending_sync_actions.iter().any(|a| {
                matches!(a, PendingSyncAction::SyncDevice { device_uuid: id, .. } if *id == device_uuid)
            }) {
                self.pending_sync_actions
                    .push_back(PendingSyncAction::SyncDevice { device_uuid, name });
            }
            return;
        };
        let tx = self.bg_tx.clone();
        self.status_banner = format!("Syncing with {name}...");
        self.rt.spawn(async move {
            let result = service
                .sync_with_device(device_uuid)
                .await
                .map_err(|e| e.to_string());
            let _ = tx.send(BgResult::SyncDeviceFinished {
                device_name: name,
                result,
            });
        });
    }

    fn spawn_unpair_device(&mut self, device_uuid: Uuid, name: String) {
        self.ensure_sync_service();
        let Some(service) = self.sync_service.clone() else {
            if !self.pending_sync_actions.iter().any(|a| {
                matches!(a, PendingSyncAction::UnpairDevice { device_uuid: id, .. } if *id == device_uuid)
            }) {
                self.pending_sync_actions
                    .push_back(PendingSyncAction::UnpairDevice { device_uuid, name });
            }
            return;
        };
        let tx = self.bg_tx.clone();
        self.status_banner = format!("Unpairing {name}...");
        self.rt.spawn(async move {
            let result = service
                .unpair_device(device_uuid)
                .await
                .map_err(|e| e.to_string());
            let _ = tx.send(BgResult::UnpairDeviceFinished {
                device_name: name,
                result,
            });
        });
    }

    fn run_pending_sync_action(&mut self, action: PendingSyncAction) {
        match action {
            PendingSyncAction::Refresh => self.request_sync_refresh(false),
            PendingSyncAction::StartPairing => self.spawn_start_pairing(),
            PendingSyncAction::CompletePairing { pin, device_name } => {
                self.spawn_complete_pairing(pin, device_name)
            }
            PendingSyncAction::ConnectPeer { address } => self.spawn_connect_peer(address),
            PendingSyncAction::SyncDevice { device_uuid, name } => {
                self.spawn_sync_device(device_uuid, name)
            }
            PendingSyncAction::UnpairDevice { device_uuid, name } => {
                self.spawn_unpair_device(device_uuid, name)
            }
        }
    }

    /// Drain background task results and advance periodic playback/download/sync state.
    ///
    /// Called once at the top of every frame; also usable directly by headless tests.
    pub fn tick(&mut self) {
        self.pump_background_results();
        self.sync_player_state();
        self.maybe_poll_downloads();
        self.maybe_poll_sync();
    }

    fn pump_background_results(&mut self) {
        for _ in 0..MAX_BACKGROUND_RESULTS_PER_TICK {
            match self.bg_rx.try_recv() {
                Ok(msg) => self.apply_background_result(msg),
                Err(tokio::sync::mpsc::error::TryRecvError::Empty) => break,
                Err(tokio::sync::mpsc::error::TryRecvError::Disconnected) => break,
            }
        }
    }

    fn apply_background_result(&mut self, msg: BgResult) {
        match msg {
            BgResult::DownloadQueued { title, result } => match result {
                Ok(progress) => {
                    let title = if progress.title.trim().is_empty() {
                        title
                    } else {
                        progress.title
                    };
                    self.search.text.clear();
                    self.search.cursor = 0;
                    self.download_activity_active = true;
                    self.request_downloads_refresh(false);
                    self.status_banner = format!("Queued download \"{title}\"");
                }
                Err(e) => {
                    self.status_banner = format!("Download error: {e}");
                    if self.downloads.is_empty() {
                        self.download_activity_active = false;
                    }
                }
            },
            BgResult::PoTokenHarvestFinished { result } => match result {
                Ok(token) => {
                    self.status_banner = format!(
                        "Harvested PO token for {} ({} chars)",
                        token.video_id,
                        token.po_token.len()
                    );
                }
                Err(e) => {
                    self.status_banner = format!("PO-token harvest failed: {e}");
                }
            },
            BgResult::YouTubeSearchFinished { query, result } => {
                self.apply_youtube_search_result(&query, result);
            }
            BgResult::DownloadControlDone {
                error_prefix,
                result,
            } => {
                if let Err(e) = result {
                    self.status_banner = format!("{error_prefix}: {e}");
                }
                self.request_downloads_refresh(false);
            }
            BgResult::DownloadsListed { downloads } => {
                self.downloads_refresh_in_flight = false;
                let completed = self.apply_downloads_list(downloads);
                if self.downloads_refresh_announce {
                    self.downloads_refresh_announce = false;
                    if !completed {
                        self.status_banner = format!("{} active downloads", self.downloads.len());
                    }
                }
            }
            BgResult::LibraryScanFinished { origin, result } => {
                self.finish_library_scan(origin, result);
            }
            BgResult::SyncServiceReady {
                discovery,
                service,
                start_error,
                init_error,
            } => {
                self.sync_init_in_progress = false;
                if let Some(e) = start_error {
                    warn!(error = %e, "Iroh discovery unavailable; sync running in offline mode");
                }
                if let Some(e) = init_error {
                    warn!(error = %e, "SyncService initialization failed");
                }
                self.discovery = Some(discovery);
                self.sync_service = Some(service);
                let pending: Vec<PendingSyncAction> = self.pending_sync_actions.drain(..).collect();
                if pending.is_empty() {
                    self.request_sync_refresh(false);
                } else {
                    for action in pending {
                        self.run_pending_sync_action(action);
                    }
                }
            }
            BgResult::SyncStateRefreshed { devices, status } => {
                self.apply_sync_state(devices, status);
            }
            BgResult::PairingStarted { result } => match result {
                Ok(info) => {
                    self.pairing_pin = info.pin.clone();
                    self.pairing_code = format!("Pairing PIN: {}", info.pin);
                    self.pairing_ticket = info.ticket.unwrap_or_else(|| info.qr_data.clone());
                    self.status_banner = "Pairing session active (QR + PIN ready)".into();
                }
                Err(e) => {
                    self.status_banner = format!("Pairing failed: {e}");
                }
            },
            BgResult::PairingCompleted { pin, result } => match result {
                Ok(device) => {
                    if self.search.text.trim() == pin {
                        self.search.text.clear();
                        self.search.cursor = 0;
                    }
                    self.pairing_code.clear();
                    self.pairing_ticket.clear();
                    self.pairing_pin.clear();
                    self.status_banner = format!("Paired with {}", device.name);
                    self.request_sync_refresh(false);
                }
                Err(e) => {
                    self.status_banner = format!("Pairing failed: {e}");
                }
            },
            BgResult::PeerConnected { address, result } => match result {
                Ok(message) => {
                    if self.search.text.trim() == address {
                        self.search.text.clear();
                        self.search.cursor = 0;
                    }
                    self.status_banner = message;
                    self.request_sync_refresh(false);
                }
                Err(e) => {
                    self.status_banner = format!("Connect peer failed: {e}");
                }
            },
            BgResult::SyncDeviceFinished {
                device_name,
                result,
            } => {
                match result {
                    Ok(()) => self.status_banner = format!("Synced with {device_name}"),
                    Err(e) => self.status_banner = format!("Sync with {device_name} failed: {e}"),
                }
                self.request_sync_refresh(false);
            }
            BgResult::UnpairDeviceFinished {
                device_name,
                result,
            } => {
                match result {
                    Ok(()) => self.status_banner = format!("Unpaired {device_name}"),
                    Err(e) => self.status_banner = format!("Unpair failed: {e}"),
                }
                self.request_sync_refresh(false);
            }
            BgResult::AutoAdvanced { result } => {
                self.auto_advance_in_flight = false;
                match result {
                    Ok(Some(track)) => {
                        if let Some(row) = self.catalog.iter().find(|r| r.track_uuid == track.id) {
                            self.playing_track_id = row.id;
                            self.playback_duration_secs = row.duration_secs as f64;
                        } else {
                            self.playback_duration_secs = track.duration_secs as f64;
                        }
                        self.is_playing = true;
                        self.progress = 0.0;
                        self.playback_position_secs = 0.0;
                        self.player_was_playing = false;
                    }
                    Ok(None) => {
                        self.is_playing = false;
                        self.player_was_playing = false;
                        if self.playback_duration_secs > 0.0 {
                            self.playback_position_secs = self.playback_duration_secs;
                            self.progress = 1.0;
                        }
                    }
                    Err(e) => {
                        self.is_playing = false;
                        self.player_was_playing = false;
                        warn!(error = %e, "Auto-advance failed");
                        self.status_banner = format!("Playback error: {e}");
                    }
                }
            }
        }
    }

    fn sync_player_state(&mut self) {
        let Some(player) = self.player.clone() else {
            return;
        };
        let recently_seeking = player.is_recently_seeking();
        let snapshot = self.rt.block_on(async {
            let (is_playing, is_empty) = player.sink_snapshot().await;
            let position = player.current_position().await;
            let duration = player.duration().await;
            let elapsed = player.play_started_elapsed().await;
            (is_playing, is_empty, position, duration, elapsed)
        });
        let (is_playing_sink, is_empty, position, player_duration, elapsed_opt) = snapshot;

        let row_duration_secs = self
            .catalog
            .iter()
            .find(|t| t.id == self.playing_track_id)
            .map(|t| t.duration_secs as f64)
            .unwrap_or(0.0);
        let duration_secs = if player_duration.is_zero() {
            row_duration_secs
        } else {
            player_duration.as_secs_f64()
        };
        if duration_secs > 0.0 {
            self.playback_duration_secs = duration_secs;
            self.playback_position_secs = position.as_secs_f64().clamp(0.0, duration_secs);
            self.progress = (self.playback_position_secs / duration_secs).clamp(0.0, 1.0) as f32;
        } else if !position.is_zero() {
            self.playback_position_secs = position.as_secs_f64();
        }

        if !self.auto_advance_in_flight {
            self.is_playing = is_playing_sink;
        }

        let track_just_ended = self.player_was_playing && !recently_seeking && {
            if !player_duration.is_zero() {
                let pos = position;
                let dur = player_duration;
                (is_empty && elapsed_opt.is_some() && pos >= dur.saturating_sub(TRACK_END_EPSILON))
                    || elapsed_opt.is_some_and(|e| e >= dur + Duration::from_millis(500))
                    || (dur <= Duration::from_millis(1500)
                        && elapsed_opt.is_some_and(|e| {
                            e + TRACK_END_EPSILON >= dur
                                || e >= dur
                                    .saturating_sub(TRACK_END_EPSILON)
                                    .max(TRACK_END_MIN_GUARD)
                        }))
            } else {
                is_empty && elapsed_opt.is_some_and(|e| e > TRACK_END_MIN_GUARD)
            }
        };

        if track_just_ended && !self.auto_advance_in_flight {
            self.auto_advance_in_flight = true;
            self.is_playing = false;
            let tx = self.bg_tx.clone();
            let player = player.clone();
            self.rt.spawn(async move {
                let result = player
                    .next_for_auto_advance()
                    .await
                    .map_err(|e| e.to_string());
                if !matches!(&result, Ok(Some(_))) {
                    let _ = player.stop_at_end().await;
                }
                let _ = tx.send(BgResult::AutoAdvanced { result });
            });
        }
        self.player_was_playing = is_playing_sink;
    }

    fn maybe_poll_downloads(&mut self) {
        if self.active_nav != 4 && !self.download_activity_active {
            return;
        }
        if self.last_downloads_poll.elapsed() >= DOWNLOAD_POLL_INTERVAL {
            self.last_downloads_poll = Instant::now();
            self.request_downloads_refresh(false);
        }
    }

    fn maybe_poll_sync(&mut self) {
        if self.active_nav != 6 || self.active_playlist != 0 {
            return;
        }
        if self.sync_service.is_none() || self.sync_refresh_in_flight {
            return;
        }
        if self.last_sync_poll.elapsed() >= SYNC_POLL_INTERVAL {
            self.last_sync_poll = Instant::now();
            self.request_sync_refresh(false);
        }
    }

    /// Persist `self.settings` to `settings.toml`.
    pub fn save_settings(&mut self) -> Result<(), String> {
        self.settings.audio.volume = self.volume;
        self.settings
            .save_to_path(&self.config_path)
            .map_err(|e| format!("Failed to save settings.toml: {e}"))?;
        Ok(())
    }

    /// Scan configured library paths (or a single directory if provided) into SQLite.
    pub fn scan_library(&mut self, override_path: Option<PathBuf>) -> usize {
        let mut added_scan_path = false;
        let paths: Vec<PathBuf> = match override_path {
            Some(p) => {
                if !self.settings.library.scan_paths.contains(&p) {
                    self.settings.library.scan_paths.push(p.clone());
                    added_scan_path = true;
                }
                vec![p]
            }
            None => self.settings.library.scan_paths.clone(),
        };
        if added_scan_path {
            if let Err(e) = self.save_settings() {
                warn!(error = %e, "Failed to persist added scan path");
            }
        }

        let scanner = DesktopScanner::default_audio();
        match self
            .rt
            .block_on(scanner.scan_library_paths(&paths, self.track_repo.clone()))
        {
            Ok(summary) => {
                self.reload_from_db();
                self.status_banner = format!(
                    "Library scan complete: {} added, {} updated, {} removed",
                    summary.tracks_added, summary.tracks_updated, summary.tracks_removed
                );
                summary.tracks_added as usize
            }
            Err(e) => {
                warn!(error = %e, "Library scan failed");
                self.status_banner = format!("Library scan failed: {e}");
                0
            }
        }
    }

    pub fn database(&self) -> &Arc<Database> {
        &self.db
    }

    pub fn po_token_cache(&self) -> &PoTokenCache {
        &self.po_token_cache
    }

    pub fn po_token_harvester(&self) -> &Arc<PoTokenHarvester> {
        &self.po_token_harvester
    }

    pub fn downloader(&self) -> &Downloader {
        &self.downloader
    }

    pub fn download_service(&self) -> &DownloadService {
        &self.download_service
    }

    pub fn po_token_service(&self) -> &PoTokenService {
        &self.po_token_service
    }

    pub fn download_webview_host(&self) -> &Arc<dyn DownloadWebViewHost> {
        &self.download_webview_host
    }

    pub fn youtube_result_count(&self) -> usize {
        self.youtube_results.len()
    }

    pub fn settings(&self) -> &Settings {
        &self.settings
    }

    pub fn data_dir(&self) -> &Path {
        &self.data_dir
    }

    pub fn config_path(&self) -> &Path {
        &self.config_path
    }

    pub fn ime_visible(&self) -> bool {
        self.ime.is_visible()
    }

    pub fn track_count(&self) -> usize {
        self.catalog.len()
    }

    pub fn playlist_count(&self) -> usize {
        self.playlists.len()
    }

    pub fn paired_device_count(&self) -> usize {
        self.paired_devices.len()
    }

    pub fn pairing_code(&self) -> &str {
        &self.pairing_code
    }

    pub fn pairing_pin(&self) -> &str {
        &self.pairing_pin
    }

    pub fn status_banner(&self) -> &str {
        &self.status_banner
    }

    pub fn playing_track_id(&self) -> u64 {
        self.playing_track_id
    }

    pub fn is_playing(&self) -> bool {
        self.is_playing
    }

    fn active_user_playlist_index(&self) -> Option<usize> {
        if self.active_playlist < 101 {
            return None;
        }
        let pidx = (self.active_playlist - 101) as usize;
        if pidx < self.playlists.len() {
            Some(pidx)
        } else {
            None
        }
    }

    fn restore_active_playlist_index(&mut self, pidx: usize) {
        self.active_playlist = if pidx < self.playlists.len() {
            101 + pidx as u64
        } else {
            0
        };
    }

    fn playlist_track_uuid_for_row(&self, row_id: u64) -> Option<Uuid> {
        self.catalog
            .iter()
            .find(|t| t.id == row_id)
            .map(|t| t.track_uuid)
    }

    fn rename_active_playlist(&mut self) {
        let Some(pidx) = self.active_user_playlist_index() else {
            return;
        };
        let raw = self.search.text.trim();
        if raw.is_empty() || raw.starts_with("http://") || raw.starts_with("https://") {
            self.status_banner =
                "Type a new playlist name in the top bar, then click Rename".into();
            return;
        }
        let Some(mut playlist) = self.playlists.get(pidx).cloned() else {
            return;
        };
        let old_name = playlist.name.clone();
        let new_name = raw.to_string();
        playlist.name = new_name.clone();
        match self.rt.block_on(self.playlist_repo.update(&playlist)) {
            Ok(()) => {
                self.reload_from_db();
                self.restore_active_playlist_index(pidx);
                self.search.text.clear();
                self.search.cursor = 0;
                self.status_banner = format!("Renamed playlist \"{old_name}\" to \"{new_name}\"");
            }
            Err(e) => {
                self.status_banner = format!("Failed to rename playlist: {e}");
            }
        }
    }

    fn remove_track_from_active_playlist(&mut self, row_id: u64) {
        let Some(pidx) = self.active_user_playlist_index() else {
            return;
        };
        let Some(track_uuid) = self.playlist_track_uuid_for_row(row_id) else {
            return;
        };
        let Some(mut playlist) = self.playlists.get(pidx).cloned() else {
            return;
        };
        let title = self
            .catalog
            .iter()
            .find(|t| t.id == row_id)
            .map(|t| t.title.clone())
            .unwrap_or_else(|| "Track".into());
        if !playlist.remove_track(track_uuid) {
            self.status_banner = "Track is not in this playlist".into();
            return;
        }
        let playlist_name = playlist.name.clone();
        match self.rt.block_on(self.playlist_repo.update(&playlist)) {
            Ok(()) => {
                self.reload_from_db();
                self.restore_active_playlist_index(pidx);
                self.status_banner = format!("Removed \"{title}\" from \"{playlist_name}\"");
            }
            Err(e) => {
                self.status_banner = format!("Failed to remove track from playlist: {e}");
            }
        }
    }

    fn move_track_in_active_playlist(&mut self, row_id: u64, offset: isize) {
        let Some(pidx) = self.active_user_playlist_index() else {
            return;
        };
        let Some(track_uuid) = self.playlist_track_uuid_for_row(row_id) else {
            return;
        };
        let Some(mut playlist) = self.playlists.get(pidx).cloned() else {
            return;
        };
        let Some(pos) = playlist.track_ids.iter().position(|id| *id == track_uuid) else {
            return;
        };
        let Some(target) = pos.checked_add_signed(offset) else {
            return;
        };
        if target >= playlist.track_ids.len() {
            return;
        }
        playlist.track_ids.swap(pos, target);
        let title = self
            .catalog
            .iter()
            .find(|t| t.id == row_id)
            .map(|t| t.title.clone())
            .unwrap_or_else(|| "Track".into());
        match self.rt.block_on(self.playlist_repo.update(&playlist)) {
            Ok(()) => {
                self.reload_from_db();
                self.restore_active_playlist_index(pidx);
                self.status_banner = format!(
                    "Moved \"{title}\" {} in \"{}\"",
                    if offset < 0 { "up" } else { "down" },
                    playlist.name
                );
            }
            Err(e) => {
                self.status_banner = format!("Failed to reorder playlist: {e}");
            }
        }
    }

    fn filtered_indices(&self) -> Vec<usize> {
        let q = self.search.text.trim().to_ascii_lowercase();
        let matches_query = |t: &TrackRow| {
            q.is_empty()
                || t.title.to_ascii_lowercase().contains(&q)
                || t.artist.to_ascii_lowercase().contains(&q)
                || t.album.to_ascii_lowercase().contains(&q)
        };

        let active_playlist_tracks: Option<&[Uuid]> = if self.active_playlist >= 101 {
            let pidx = (self.active_playlist - 101) as usize;
            self.playlists.get(pidx).map(|p| p.track_ids.as_slice())
        } else {
            None
        };

        if let Some(ids) = active_playlist_tracks {
            let mut ordered = Vec::new();
            for track_uuid in ids {
                if let Some((idx, track)) = self
                    .catalog
                    .iter()
                    .enumerate()
                    .find(|(_, t)| t.track_uuid == *track_uuid)
                {
                    if matches_query(track) {
                        ordered.push(idx);
                    }
                }
            }
            ordered
        } else {
            self.catalog
                .iter()
                .enumerate()
                .filter(|(_, t)| matches_query(t))
                .map(|(i, _)| i)
                .collect()
        }
    }

    /// Dispatch a single typed `UiEvent` against the real SQLite + AudioPlayer + Downloader + Sync backend.
    pub fn handle_event(&mut self, event: UiEvent) {
        self.events_dispatched += 1;
        match event {
            UiEvent::SelectNav { id } => {
                self.active_nav = id;
                self.active_playlist = 0;
                self.scroll_y = 0.0;
                if id == 4 {
                    self.refresh_downloads();
                } else if id == 6 {
                    self.refresh_sync();
                }
            }
            UiEvent::SelectPlaylist { id } => {
                self.active_playlist = id;
                self.scroll_y = 0.0;
            }
            UiEvent::CreatePlaylist => {
                let raw = self.search.text.trim();
                let name = if raw.is_empty()
                    || raw.starts_with("http://")
                    || raw.starts_with("https://")
                {
                    format!("Playlist {}", self.playlists.len() + 1)
                } else {
                    raw.to_string()
                };
                let playlist = Playlist::new(name.clone());
                match self.rt.block_on(self.playlist_repo.insert(&playlist)) {
                    Ok(()) => {
                        self.reload_from_db();
                        if let Some(item) = self.playlist_items.last() {
                            self.active_playlist = item.id;
                        }
                        self.search.text.clear();
                        self.search.cursor = 0;
                        self.status_banner = format!("Created playlist \"{name}\"");
                    }
                    Err(e) => {
                        warn!(error = %e, "Failed to create playlist");
                        self.status_banner = format!("Failed to create playlist: {e}");
                    }
                }
            }
            UiEvent::AddPlayingToPlaylist => {
                if self.active_playlist >= 101 {
                    let pidx = (self.active_playlist - 101) as usize;
                    let playing_uuid = self
                        .catalog
                        .iter()
                        .find(|t| t.id == self.playing_track_id)
                        .map(|t| t.track_uuid);
                    if let (Some(mut pl), Some(track_uuid)) =
                        (self.playlists.get(pidx).cloned(), playing_uuid)
                    {
                        if !pl.track_ids.contains(&track_uuid) {
                            pl.track_ids.push(track_uuid);
                            match self.rt.block_on(self.playlist_repo.update(&pl)) {
                                Ok(()) => {
                                    let name = pl.name.clone();
                                    self.reload_from_db();
                                    self.status_banner =
                                        format!("Added current track to \"{name}\"");
                                }
                                Err(e) => {
                                    self.status_banner = format!("Failed to update playlist: {e}");
                                }
                            }
                        } else {
                            self.status_banner = "Track is already in this playlist".into();
                        }
                    } else {
                        self.status_banner = "No track selected to add".into();
                    }
                }
            }
            UiEvent::DeleteActivePlaylist => {
                if self.active_playlist >= 101 {
                    let pidx = (self.active_playlist - 101) as usize;
                    if let Some(pl) = self.playlists.get(pidx).cloned() {
                        match self.rt.block_on(self.playlist_repo.delete(pl.id)) {
                            Ok(()) => {
                                self.active_playlist = 0;
                                self.reload_from_db();
                                self.status_banner = format!("Deleted playlist \"{}\"", pl.name);
                            }
                            Err(e) => {
                                self.status_banner = format!("Failed to delete playlist: {e}");
                            }
                        }
                    }
                }
            }
            UiEvent::RenameActivePlaylist => {
                self.rename_active_playlist();
            }
            UiEvent::RemoveFromPlaylist { id } => {
                self.remove_track_from_active_playlist(id);
            }
            UiEvent::MovePlaylistTrackUp { id } => {
                self.move_track_in_active_playlist(id, -1);
            }
            UiEvent::MovePlaylistTrackDown { id } => {
                self.move_track_in_active_playlist(id, 1);
            }
            UiEvent::ScanLibrary => {
                let candidate = self.search.text.trim().to_string();
                let override_dir = if !candidate.is_empty() {
                    let p = PathBuf::from(candidate);
                    if p.is_dir() {
                        Some(p)
                    } else {
                        None
                    }
                } else {
                    None
                };
                let mut added_scan_path = false;
                let paths = match override_dir {
                    Some(p) => {
                        if !self.settings.library.scan_paths.contains(&p) {
                            self.settings.library.scan_paths.push(p.clone());
                            added_scan_path = true;
                        }
                        vec![p]
                    }
                    None => self.settings.library.scan_paths.clone(),
                };
                if added_scan_path {
                    if let Err(e) = self.save_settings() {
                        warn!(error = %e, "Failed to persist added scan path");
                    }
                }
                self.spawn_library_scan(paths, ScanOrigin::Manual);
            }
            UiEvent::AddScanPath => {
                let raw = self.search.text.trim().to_string();
                if raw.is_empty() {
                    self.status_banner =
                        "Type a folder path in the top bar, then click Add Scan Path".into();
                } else {
                    let path = PathBuf::from(&raw);
                    if !path.is_dir() {
                        self.status_banner = format!("Scan path is not a folder: {raw}");
                    } else if self.settings.library.scan_paths.contains(&path) {
                        self.status_banner = format!("Scan path already configured: {raw}");
                    } else {
                        self.settings.library.scan_paths.push(path);
                        match self.save_settings() {
                            Ok(()) => {
                                self.search.text.clear();
                                self.search.cursor = 0;
                                self.status_banner = format!("Added scan path: {raw}");
                            }
                            Err(e) => {
                                self.status_banner = format!("Failed to save scan path: {e}");
                            }
                        }
                    }
                }
            }
            UiEvent::StartDownload => {
                let input = self.search.text.trim().to_string();
                match classify_download_input(&input) {
                    DownloadInput::YouTube { video_id, url } => {
                        let request = build_youtube_download_request(url);
                        self.spawn_download_request(request, format!("YouTube {video_id}"));
                    }
                    DownloadInput::Direct { url, title } => {
                        let request = DownloadRequest {
                            url,
                            title: title.clone(),
                            artist: None,
                            album: None,
                            platform: Some("direct".into()),
                            format: None,
                            ext: None,
                            total_bytes: None,
                            thumbnail: None,
                            headers: None,
                            expected_duration_secs: None,
                        };
                        self.spawn_download_request(request, title);
                    }
                    DownloadInput::Rejected(message) => {
                        self.status_banner = message;
                    }
                }
            }
            UiEvent::HarvestPoToken => {
                self.spawn_po_token_harvest();
            }
            UiEvent::SearchYouTube => {
                let query = self.search.text.trim().to_string();
                if query.is_empty() {
                    self.status_banner =
                        "Type a query in the top bar first, then click Search YouTube".into();
                } else {
                    self.youtube_search_in_flight = true;
                    self.youtube_results.clear();
                    self.status_banner = format!("Searching YouTube for \"{query}\"...");
                    let tx = self.bg_tx.clone();
                    self.rt.spawn(async move {
                        let result = resolver::search_youtube(&query, None).await;
                        let _ = tx.send(BgResult::YouTubeSearchFinished { query, result });
                    });
                }
            }
            UiEvent::DownloadYouTubeResult { id } => {
                if let Some(row) = self.youtube_results.iter().find(|r| r.id == id).cloned() {
                    let request = build_youtube_download_request(row.url.clone());
                    self.spawn_download_request(request, row.title);
                }
            }
            UiEvent::RefreshDownloads => {
                self.status_banner = "Refreshing downloads...".into();
                self.request_downloads_refresh(true);
            }
            UiEvent::ToggleDownloadPause { id } => {
                if let Some(row) = self.downloads.iter().find(|d| d.id == id).cloned() {
                    let tx = self.bg_tx.clone();
                    let service = self.download_service.clone();
                    let resuming = row.is_paused;
                    self.rt.spawn(async move {
                        let result = if resuming {
                            service.resume(row.download_uuid).await
                        } else {
                            service.pause(row.download_uuid).await
                        };
                        let _ = tx.send(BgResult::DownloadControlDone {
                            error_prefix: "Download toggle failed",
                            result,
                        });
                    });
                }
            }
            UiEvent::CancelDownload { id } => {
                if let Some(row) = self.downloads.iter().find(|d| d.id == id).cloned() {
                    let tx = self.bg_tx.clone();
                    let service = self.download_service.clone();
                    self.rt.spawn(async move {
                        let result = service.cancel(row.download_uuid).await;
                        let _ = tx.send(BgResult::DownloadControlDone {
                            error_prefix: "Cancel failed",
                            result,
                        });
                    });
                }
            }
            UiEvent::CycleTheme => {
                self.settings.appearance.theme = match self.settings.appearance.theme {
                    ThemeMode::Dark => ThemeMode::Light,
                    ThemeMode::Light => ThemeMode::System,
                    ThemeMode::System => ThemeMode::Dark,
                };
                self.status_banner = format!("Theme set to {}", self.settings.appearance.theme);
            }
            UiEvent::ToggleGapless => {
                self.settings.audio.gapless_playback = !self.settings.audio.gapless_playback;
                self.status_banner = format!(
                    "Gapless playback {}",
                    if self.settings.audio.gapless_playback {
                        "enabled"
                    } else {
                        "disabled"
                    }
                );
            }
            UiEvent::ToggleNormalize => {
                self.settings.audio.normalize_audio = !self.settings.audio.normalize_audio;
                self.status_banner = format!(
                    "Audio normalization {}",
                    if self.settings.audio.normalize_audio {
                        "enabled"
                    } else {
                        "disabled"
                    }
                );
            }
            UiEvent::ToggleAutoImport => {
                self.settings.library.auto_import = !self.settings.library.auto_import;
                self.status_banner = format!(
                    "Auto-import downloads {}",
                    if self.settings.library.auto_import {
                        "enabled"
                    } else {
                        "disabled"
                    }
                );
            }
            UiEvent::ToggleSystemDownloads => {
                self.settings.downloads.use_system_downloads =
                    !self.settings.downloads.use_system_downloads;
                self.status_banner = format!(
                    "System downloads (Download/Auralis) {}",
                    if self.settings.downloads.use_system_downloads {
                        "enabled"
                    } else {
                        "disabled"
                    }
                );
            }
            UiEvent::SaveSettings => match self.save_settings() {
                Ok(()) => {
                    self.status_banner =
                        format!("Settings saved to {}", self.config_path.display());
                }
                Err(e) => {
                    self.status_banner = e;
                }
            },
            UiEvent::StartPairing => {
                self.spawn_start_pairing();
            }
            UiEvent::CompletePairing => {
                let pin = self.search.text.trim().to_string();
                if pin.is_empty() {
                    self.status_banner =
                        "Enter the pairing PIN from the other device in the top bar first".into();
                } else {
                    // A remote device name is not sent over the top bar input; use a stable label.
                    self.spawn_complete_pairing(pin, "Paired Device".into());
                }
            }
            UiEvent::ConnectPeer => {
                let address = self.search.text.trim().to_string();
                if address.is_empty() {
                    self.status_banner =
                        "Paste a pairing ticket or peer address (endpoint@ip:port) in the top bar first"
                            .into();
                } else {
                    self.spawn_connect_peer(address);
                }
            }
            UiEvent::RefreshSync => {
                self.status_banner = "Refreshing sync...".into();
                self.request_sync_refresh(true);
            }
            UiEvent::SyncDevice { id } => {
                if let Some(row) = self.paired_devices.iter().find(|d| d.id == id).cloned() {
                    self.spawn_sync_device(row.device_uuid, row.name);
                }
            }
            UiEvent::UnpairDevice { id } => {
                if let Some(row) = self.paired_devices.iter().find(|d| d.id == id).cloned() {
                    self.spawn_unpair_device(row.device_uuid, row.name);
                }
            }
            UiEvent::FocusSearch => {
                self.search_focused = true;
            }
            UiEvent::ClearSearch => {
                self.search.text.clear();
                self.search.cursor = 0;
                self.youtube_results.clear();
                self.youtube_search_in_flight = false;
                self.scroll_y = 0.0;
            }
            UiEvent::ScrollTracks { delta_y } => {
                self.scroll_y = (self.scroll_y + delta_y).max(0.0);
            }
            UiEvent::PlayTrack { id } => {
                self.playing_track_id = id;
                self.is_playing = true;
                self.progress = 0.0;
                self.playback_position_secs = 0.0;
                if let Some(idx) = self.catalog.iter().position(|t| t.id == id) {
                    self.playback_duration_secs = self.catalog[idx].duration_secs as f64;
                    if let Some(track) = self.tracks.get(idx).cloned() {
                        if let Some(ref player) = self.player {
                            let queue = self.tracks.clone();
                            let _ = self.rt.block_on(async {
                                player.set_queue(queue).await;
                                player.set_current_index(Some(idx)).await;
                                player.play_track(track).await
                            });
                        }
                    }
                }
            }
            UiEvent::ToggleLike => {
                if let Some(row) = self
                    .catalog
                    .iter_mut()
                    .find(|t| t.id == self.playing_track_id)
                {
                    let new_liked = !row.liked;
                    row.liked = new_liked;
                    let id_str = row.track_uuid.to_string();
                    if let Err(e) = self
                        .rt
                        .block_on(self.track_repo.set_favorite(&id_str, new_liked))
                    {
                        warn!(error = %e, "Failed to persist favorite toggle to SQLite");
                    }
                }
            }
            UiEvent::ToggleShuffle => {
                self.shuffle = !self.shuffle;
                if let Some(ref player) = self.player {
                    self.rt.block_on(player.set_shuffle(self.shuffle));
                }
            }
            UiEvent::PrevTrack => {
                if !self.catalog.is_empty() {
                    let cur = self
                        .catalog
                        .iter()
                        .position(|t| t.id == self.playing_track_id)
                        .unwrap_or(0);
                    let prev_idx = if cur == 0 {
                        self.catalog.len() - 1
                    } else {
                        cur - 1
                    };
                    let prev_id = self.catalog[prev_idx].id;
                    self.handle_event(UiEvent::PlayTrack { id: prev_id });
                }
            }
            UiEvent::TogglePlayPause => {
                self.is_playing = !self.is_playing;
                if let Some(ref player) = self.player {
                    let playing = self.is_playing;
                    let _ = self.rt.block_on(async {
                        if playing {
                            player.resume().await
                        } else {
                            player.pause().await
                        }
                    });
                }
            }
            UiEvent::NextTrack => {
                if !self.catalog.is_empty() {
                    let cur = self
                        .catalog
                        .iter()
                        .position(|t| t.id == self.playing_track_id)
                        .unwrap_or(0);
                    let next_idx = (cur + 1) % self.catalog.len();
                    let next_id = self.catalog[next_idx].id;
                    self.handle_event(UiEvent::PlayTrack { id: next_id });
                }
            }
            UiEvent::ToggleRepeat => {
                self.repeat_mode = match self.repeat_mode {
                    RepeatMode::Off => RepeatMode::All,
                    RepeatMode::All => RepeatMode::One,
                    RepeatMode::One => RepeatMode::Off,
                };
                if let Some(ref player) = self.player {
                    self.rt.block_on(player.set_repeat_mode(self.repeat_mode));
                }
            }
            UiEvent::SeekTo { value } => {
                self.progress = value.clamp(0.0, 1.0);
                if let Some(ref player) = self.player {
                    if let Some(row) = self.catalog.iter().find(|t| t.id == self.playing_track_id) {
                        let target_secs = (row.duration_secs as f64) * (self.progress as f64);
                        self.playback_position_secs = target_secs;
                        self.playback_duration_secs = row.duration_secs as f64;
                        let _ = self
                            .rt
                            .block_on(player.seek(Duration::from_secs_f64(target_secs)));
                    }
                }
            }
            UiEvent::SetVolume { value } => {
                self.volume = value.clamp(0.0, 1.0);
                if let Some(ref player) = self.player {
                    let _ = self.rt.block_on(player.set_volume(self.volume));
                }
            }
        }
    }

    /// Run one frame of input dispatch, virtualized layout, and hit-testing.
    pub fn step_frame(
        &mut self,
        frame: &mut UiFrame,
        measurer: &mut dyn TextMeasurer,
        events: &[WindowEvent],
    ) -> FrameStats {
        self.tick();
        self.input.clear_frame_deltas();
        for ev in events {
            match ev {
                WindowEvent::PointerMove { x, y } => {
                    self.input.pointer_x = *x;
                    self.input.pointer_y = *y;
                }
                WindowEvent::PointerButton { x, y, pressed, .. } => {
                    self.input.pointer_x = *x;
                    self.input.pointer_y = *y;
                    if *pressed {
                        self.input.pointer_down = true;
                        self.input.pointer_just_pressed = true;
                    } else {
                        self.input.pointer_down = false;
                        self.input.pointer_just_released = true;
                    }
                }
                WindowEvent::Scroll { dy, .. } => {
                    self.input.scroll_delta_y += *dy;
                }
                WindowEvent::Key {
                    scancode,
                    keysym,
                    pressed,
                    modifiers,
                } => {
                    self.input.key_events.push(KeyEvent {
                        scancode: *scancode,
                        keysym: *keysym,
                        pressed: *pressed,
                        modifiers: *modifiers,
                    });
                }
                WindowEvent::TextInput(s) => {
                    self.input.text_input.push_str(s);
                }
                WindowEvent::Resize { .. } => {}
            }
        }

        if self.search_focused {
            let res = self
                .search
                .apply_input(&self.input.text_input, &self.input.key_events);
            if res.changed {
                self.scroll_y = 0.0;
            }
            if res.escaped || res.submitted {
                self.search_focused = false;
                self.input.focused_id = 0;
            }
        }

        let filtered = self.filtered_indices();
        let total = filtered.len();
        let viewport_h = (frame.viewport_h - 190.0).max(120.0);
        let content_h = (total as f32) * TRACK_ROW_STRIDE;
        self.scroll_y = clamp_scroll_y(self.scroll_y, content_h, viewport_h);

        let range = virtual_window(
            total,
            TRACK_ROW_STRIDE,
            self.scroll_y,
            viewport_h,
            LIST_OVERSCAN,
        );
        let top_spacer_h = (range.start as f32) * TRACK_ROW_STRIDE;
        let bottom_spacer_h = ((total.saturating_sub(range.end)) as f32) * TRACK_ROW_STRIDE;
        let mut visible_tracks: Vec<TrackRow> = filtered[range]
            .iter()
            .map(|&idx| self.catalog[idx].clone())
            .collect();
        if let Some(pidx) = self.active_user_playlist_index() {
            let playlist_ids = self.playlists[pidx].track_ids.clone();
            for track in &mut visible_tracks {
                if let Some(pos) = playlist_ids.iter().position(|id| *id == track.track_uuid) {
                    track.in_playlist = true;
                    track.can_move_up = pos > 0;
                    track.can_move_down = pos + 1 < playlist_ids.len();
                }
            }
        }

        let section_title = if self.active_playlist == 0 && self.active_nav == 4 {
            "Downloads"
        } else if self.active_playlist == 0 && self.active_nav == 5 {
            "Settings"
        } else if self.active_playlist == 0 && self.active_nav == 6 {
            "P2P Sync"
        } else if !self.search.text.trim().is_empty() {
            "Search Results"
        } else if let Some(pl) = self
            .playlist_items
            .iter()
            .find(|p| p.id == self.active_playlist)
        {
            pl.name.as_str()
        } else {
            self.nav_items
                .iter()
                .find(|n| n.id == self.active_nav)
                .map(|n| n.label.as_str())
                .unwrap_or("Library")
        };

        let track_count_label = if self.active_playlist == 0 && self.active_nav == 4 {
            format!("{} active", self.downloads.len())
        } else if self.active_playlist == 0 && self.active_nav == 5 {
            format!("v{}", env!("CARGO_PKG_VERSION"))
        } else if self.active_playlist == 0 && self.active_nav == 6 {
            format!("{} paired", self.paired_devices.len())
        } else {
            format!("{} tracks", total)
        };

        let settings_theme_label = match self.settings.appearance.theme {
            ThemeMode::Dark => "Dark",
            ThemeMode::Light => "Light",
            ThemeMode::System => "System",
        };

        let settings_scan_paths_label = if self.settings.library.scan_paths.is_empty() {
            "No scan paths configured".to_string()
        } else {
            self.settings
                .library
                .scan_paths
                .iter()
                .map(|p| p.display().to_string())
                .collect::<Vec<_>>()
                .join(", ")
        };

        let (np_title, np_artist, np_liked, np_dur_secs) = self
            .catalog
            .iter()
            .find(|t| t.id == self.playing_track_id)
            .map(|t| {
                (
                    t.title.as_str(),
                    t.artist.as_str(),
                    t.liked,
                    t.duration_secs,
                )
            })
            .unwrap_or(("No track loaded", "Add music to your library", false, 0));

        let ui_duration_secs = if self.playback_duration_secs > 0.0 {
            self.playback_duration_secs.round().max(0.0) as u32
        } else {
            np_dur_secs
        };
        let elapsed_secs = if self.playback_duration_secs > 0.0 {
            self.playback_position_secs
                .clamp(0.0, self.playback_duration_secs)
                .round()
                .max(0.0) as u32
        } else {
            ((np_dur_secs as f32) * self.progress).round() as u32
        };
        let elapsed_label = format_mmss(elapsed_secs);
        let duration_label = format_mmss(ui_duration_secs);
        let show_youtube_panel = self.active_playlist == 0
            && self.active_nav == 2
            && (self.youtube_search_in_flight || !self.youtube_results.is_empty());

        let view = ShellView {
            nav_items: &self.nav_items,
            active_nav: self.active_nav,
            playlists: &self.playlist_items,
            active_playlist: self.active_playlist,
            query: &self.search.text,
            search_focused: self.search_focused,
            status_banner: &self.status_banner,
            section_title,
            track_count_label: &track_count_label,
            downloads: &self.downloads,
            youtube_results: &self.youtube_results,
            youtube_searching: self.youtube_search_in_flight,
            show_youtube_panel,
            settings_theme_label,
            settings_gapless: self.settings.audio.gapless_playback,
            settings_normalize: self.settings.audio.normalize_audio,
            settings_auto_import: self.settings.library.auto_import,
            settings_system_downloads: self.settings.downloads.use_system_downloads,
            settings_scan_paths_label: &settings_scan_paths_label,
            sync_status_label: &self.sync_status_label,
            pairing_code: &self.pairing_code,
            pairing_ticket: &self.pairing_ticket,
            paired_devices: &self.paired_devices,
            scroll_y: self.scroll_y,
            top_spacer_h,
            bottom_spacer_h,
            visible_tracks: &visible_tracks,
            playing_track_id: self.playing_track_id,
            now_playing_cover_tex: 0,
            now_playing_title: np_title,
            now_playing_artist: np_artist,
            now_playing_liked: np_liked,
            is_playing: self.is_playing,
            shuffle: self.shuffle,
            repeat: self.repeat_mode != RepeatMode::Off,
            progress: self.progress,
            elapsed_label: &elapsed_label,
            duration_label: &duration_label,
            volume: self.volume,
        };

        build_auralis_shell(frame, NO_NODE, &view);
        frame.layout(measurer);
        frame.hit_test(&mut self.input, &mut self.hits);

        if self.input.focused_id == 0 && self.input.pointer_just_pressed {
            self.search_focused = false;
        }

        let hits = std::mem::take(&mut self.hits);
        for raw in hits {
            let ev = dispatch_ui_event(raw);
            if let UiEvent::ScrollTracks { delta_y } = ev {
                self.scroll_y = clamp_scroll_y(self.scroll_y + delta_y, content_h, viewport_h);
                self.events_dispatched += 1;
            } else {
                self.handle_event(ev);
            }
        }

        self.ime.sync_ime_visibility(self.search_focused);

        FrameStats {
            visible_rows: visible_tracks.len(),
            total_filtered_rows: total,
            events_dispatched: self.events_dispatched,
        }
    }

    /// Launch the native Auralis application (zero Tauri).
    ///
    /// - When compiled with `--features link-zgraphics` and given SPIR-V shaders
    ///   (CLI args, `build.rs`-discovered `AURALIS_UI_{VERT,FRAG}_SPV`, or
    ///   `shaders/ui_sdf.{vert,frag}.spv`), opens a live `z-graphics` window.
    /// - With `--headless` (or when built without `link-zgraphics`), runs a native
    ///   `MockBackend` frame against the real SQLite database and exits cleanly.
    pub fn run() {
        let data_dir = Self::default_data_dir();
        info!(data_dir = %data_dir.display(), "Starting native Auralis (aur-ui + z-graphics, zero Tauri)");

        let mut app = match Self::new(&data_dir) {
            Ok(a) => a,
            Err(e) => {
                tracing::error!(error = %e, "Failed to initialize native Auralis backend");
                return;
            }
        };

        let args: Vec<String> = std::env::args().collect();
        let headless = args.iter().any(|a| a == "--headless");

        let cfg = WindowConfig {
            title: "Auralis".into(),
            ..WindowConfig::default()
        };

        #[cfg(feature = "link-zgraphics")]
        if !headless {
            let vert_path = args
                .get(1)
                .map(PathBuf::from)
                .or_else(|| option_env!("AURALIS_UI_VERT_SPV").map(PathBuf::from))
                .unwrap_or_else(|| PathBuf::from("shaders/ui_sdf.vert.spv"));
            let frag_path = args
                .get(2)
                .map(PathBuf::from)
                .or_else(|| option_env!("AURALIS_UI_FRAG_SPV").map(PathBuf::from))
                .unwrap_or_else(|| PathBuf::from("shaders/ui_sdf.frag.spv"));
            if let (Ok(vert_spv), Ok(frag_spv)) =
                (std::fs::read(&vert_path), std::fs::read(&frag_path))
            {
                let mut runner = aur_ui::window::ZgWindowRunner::open(cfg, &vert_spv, &frag_spv)
                    .expect("failed to open z-graphics window");
                let mut atlas = FontAtlas::new(512, 512);
                let mut measurer = aur_ui::runtime::CachedTextMeasurer::new();
                let _ = runner.run(&mut atlas, |frame, events, _dpi| {
                    app.step_frame(frame, &mut measurer, events);
                });
                return;
            }
            warn!(
                vert = %vert_path.display(),
                frag = %frag_path.display(),
                "Compiled UI SPIR-V shaders not found; falling back to headless frame check"
            );
        }

        let _ = headless;
        let mut atlas = FontAtlas::new(512, 512);
        let mut renderer = ZGraphicsRenderer::new(MockBackend::new());
        renderer.set_clear_color(cfg.clear_rgba);
        let mut frame = UiFrame::new(cfg.width as f32, cfg.height as f32, 1.0);
        frame.begin_frame(cfg.width as f32, cfg.height as f32, 1.0);
        let stats = app.step_frame(&mut frame, &mut atlas, &[]);
        let render_stats = renderer
            .render_frame(&frame, &mut atlas)
            .expect("headless render_frame");
        info!(
            tracks = app.track_count(),
            playlists = app.playlist_count(),
            visible_rows = stats.visible_rows,
            vertices = render_stats.vertex_count,
            batches = render_stats.batch_count,
            atlas_uploaded = render_stats.atlas_uploaded,
            "Native Auralis frame rendered cleanly (zero Tauri)"
        );
    }
}

fn format_mmss(secs: u32) -> String {
    format!("{}:{:02}", secs / 60, secs % 60)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::models::{AudioFormat, DeviceType};
    use crate::domain::repositories::SyncRepository;
    use crate::infrastructure::media::MockDownloadWebViewHost;

    /// Pump background task results through `tick()` until `predicate` holds or
    /// the timeout elapses. Used to verify async handlers without blocking the
    /// UI thread.
    fn pump_until(
        app: &mut NativeAuralisApp,
        timeout: Duration,
        mut predicate: impl FnMut(&NativeAuralisApp) -> bool,
    ) -> bool {
        let deadline = Instant::now() + timeout;
        loop {
            app.tick();
            if predicate(app) {
                return true;
            }
            if Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn native_app_loads_sqlite_library_and_persists_favorite_without_tauri() {
        let tmp = std::env::temp_dir().join(format!("auralis_native_test_{}", Uuid::new_v4()));
        std::fs::create_dir_all(&tmp).unwrap();

        let mut app = NativeAuralisApp::new(&tmp).expect("NativeAuralisApp::new");

        let mut t1 = Track::new(
            "Nuvole Bianche".into(),
            "/music/nuvole.flac".into(),
            357,
            AudioFormat::Flac,
        );
        t1.artist = Some("Ludovico Einaudi".into());
        t1.album = Some("Una Mattina".into());
        t1.is_favorite = false;

        let mut t2 = Track::new(
            "Clair de Lune".into(),
            "/music/clair.mp3".into(),
            302,
            AudioFormat::Mp3,
        );
        t2.artist = Some("Claude Debussy".into());
        t2.album = Some("Suite Bergamasque".into());

        let mut pl = Playlist::new("Late Night Piano".into());
        pl.track_ids.push(t1.id);

        app.rt
            .block_on(async {
                app.track_repo.insert(&t1).await?;
                app.track_repo.insert(&t2).await?;
                app.playlist_repo.insert(&pl).await?;
                Ok::<(), Box<dyn std::error::Error + Send + Sync>>(())
            })
            .expect("seed sqlite");

        app.reload_from_db();
        assert_eq!(app.track_count(), 2);
        assert_eq!(app.playlist_count(), 1);

        let mut atlas = FontAtlas::new(512, 512);
        let mut renderer = ZGraphicsRenderer::new(MockBackend::new());
        let mut frame = UiFrame::new(1280.0, 800.0, 1.0);
        frame.begin_frame(1280.0, 800.0, 1.0);
        let s1 = app.step_frame(&mut frame, &mut atlas, &[]);
        let r1 = renderer.render_frame(&frame, &mut atlas).expect("frame 1");
        assert_eq!(s1.visible_rows, 2);
        assert!(r1.vertex_count > 0);
        assert!(r1.batch_count > 0);
        assert!(r1.atlas_uploaded);

        let t1_row_id = app
            .catalog
            .iter()
            .find(|r| r.track_uuid == t1.id)
            .unwrap()
            .id;
        app.handle_event(UiEvent::PlayTrack { id: t1_row_id });
        app.handle_event(UiEvent::ToggleLike);

        let reloaded = app
            .rt
            .block_on(app.track_repo.find_by_id(t1.id))
            .unwrap()
            .expect("track in sqlite");
        assert!(
            reloaded.is_favorite,
            "ToggleLike must persist favorite state to SQLite"
        );

        app.handle_event(UiEvent::FocusSearch);
        frame.begin_frame(1280.0, 800.0, 1.0);
        let s2 = app.step_frame(
            &mut frame,
            &mut atlas,
            &[WindowEvent::TextInput("Debussy".into())],
        );
        assert_eq!(s2.total_filtered_rows, 1);
        assert!(app.ime_visible());

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn native_app_playlist_crud_persists_to_sqlite() {
        let tmp = std::env::temp_dir().join(format!("auralis_pl_test_{}", Uuid::new_v4()));
        std::fs::create_dir_all(&tmp).unwrap();

        let mut app = NativeAuralisApp::new(&tmp).expect("NativeAuralisApp::new");
        let track = Track::new(
            "Gymnopedie No. 1".into(),
            "/music/satie.flac".into(),
            210,
            AudioFormat::Flac,
        );
        app.rt.block_on(app.track_repo.insert(&track)).unwrap();
        app.reload_from_db();

        app.search.text = "Focus Mix".into();
        app.handle_event(UiEvent::CreatePlaylist);
        assert_eq!(app.playlist_count(), 1);
        assert_eq!(app.playlists[0].name, "Focus Mix");

        app.handle_event(UiEvent::AddPlayingToPlaylist);
        assert_eq!(app.playlists[0].track_ids.len(), 1);
        assert_eq!(app.playlists[0].track_ids[0], track.id);

        app.handle_event(UiEvent::DeleteActivePlaylist);
        assert_eq!(app.playlist_count(), 0);
        assert_eq!(app.active_playlist, 0);

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn native_app_settings_editor_persists_and_reloads() {
        let tmp = std::env::temp_dir().join(format!("auralis_cfg_test_{}", Uuid::new_v4()));
        std::fs::create_dir_all(&tmp).unwrap();

        let mut app = NativeAuralisApp::new(&tmp).expect("NativeAuralisApp::new");
        let initial_theme = app.settings().appearance.theme;
        let initial_gapless = app.settings().audio.gapless_playback;
        let initial_norm = app.settings().audio.normalize_audio;
        let initial_auto = app.settings().library.auto_import;

        app.handle_event(UiEvent::CycleTheme);
        app.handle_event(UiEvent::ToggleGapless);
        app.handle_event(UiEvent::ToggleNormalize);
        app.handle_event(UiEvent::ToggleAutoImport);
        app.handle_event(UiEvent::SaveSettings);

        let reloaded = Settings::load_from_path(app.config_path()).expect("reload settings.toml");
        assert_ne!(reloaded.appearance.theme, initial_theme);
        assert_eq!(reloaded.audio.gapless_playback, !initial_gapless);
        assert_eq!(reloaded.audio.normalize_audio, !initial_norm);
        assert_eq!(reloaded.library.auto_import, !initial_auto);

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn native_app_renders_downloads_settings_sync_and_scans_library() {
        let tmp = std::env::temp_dir().join(format!("auralis_views_test_{}", Uuid::new_v4()));
        let music_dir = tmp.join("music");
        std::fs::create_dir_all(&music_dir).unwrap();

        let mut app = NativeAuralisApp::new(&tmp).expect("NativeAuralisApp::new");

        let added = app.scan_library(Some(music_dir));
        assert_eq!(added, 0);
        assert!(app.status_banner().contains("Library scan complete"));

        let dev = PairedDevice::new("Pixel 9 Pro".into(), DeviceType::Mobile);
        app.rt
            .block_on(app.sync_repo.save_paired_device(&dev))
            .expect("save paired device");

        let mut atlas = FontAtlas::new(512, 512);
        let mut renderer = ZGraphicsRenderer::new(MockBackend::new());
        let mut frame = UiFrame::new(1280.0, 800.0, 1.0);

        for nav_id in [4u64, 5u64, 6u64] {
            app.handle_event(UiEvent::SelectNav { id: nav_id });
            frame.begin_frame(1280.0, 800.0, 1.0);
            let _ = app.step_frame(&mut frame, &mut atlas, &[]);
            let stats = renderer
                .render_frame(&frame, &mut atlas)
                .expect("render secondary panel");
            assert!(stats.vertex_count > 0, "nav {nav_id} must produce vertices");
            assert!(stats.batch_count > 0, "nav {nav_id} must produce batches");
        }

        assert!(
            pump_until(&mut app, Duration::from_secs(10), |app| {
                app.paired_device_count() == 1
            }),
            "async sync refresh must surface the paired device; banner: {}",
            app.status_banner()
        );

        app.handle_event(UiEvent::StartPairing);
        assert!(
            pump_until(&mut app, Duration::from_secs(10), |app| {
                app.pairing_code().starts_with("Pairing PIN:")
            }),
            "StartPairing should populate PIN asynchronously, got: {} (banner: {})",
            app.pairing_code(),
            app.status_banner()
        );

        let dev_row_id = app.paired_devices[0].id;
        app.handle_event(UiEvent::UnpairDevice { id: dev_row_id });
        assert!(
            pump_until(&mut app, Duration::from_secs(10), |app| {
                app.paired_device_count() == 0
            }),
            "UnpairDevice should remove the device asynchronously; banner: {}",
            app.status_banner()
        );

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn native_app_refresh_downloads_is_non_blocking_and_tick_applies_result() {
        let tmp = std::env::temp_dir().join(format!("auralis_dl_tick_test_{}", Uuid::new_v4()));
        std::fs::create_dir_all(&tmp).unwrap();

        let mut app = NativeAuralisApp::new(&tmp).expect("NativeAuralisApp::new");

        app.handle_event(UiEvent::RefreshDownloads);
        assert_eq!(app.status_banner(), "Refreshing downloads...");
        assert!(app.downloads.is_empty());

        assert!(
            pump_until(&mut app, Duration::from_secs(5), |app| {
                app.status_banner().contains("active downloads")
            }),
            "tick should drain the downloads refresh result; banner: {}",
            app.status_banner()
        );

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn native_app_download_lifecycle_updates_rows_and_completion_once() {
        let tmp = std::env::temp_dir().join(format!("auralis_dl_state_test_{}", Uuid::new_v4()));
        std::fs::create_dir_all(&tmp).unwrap();

        let mut app = NativeAuralisApp::new(&tmp).expect("NativeAuralisApp::new");
        app.settings.library.auto_import = false;

        let mut progress = DownloadProgress::new(
            "https://example.invalid/a.mp3".into(),
            "Test Track".into(),
            AudioFormat::Mp3,
        );
        progress.status = DownloadStatus::Downloading;
        progress.progress = 0.5;

        assert!(!app.apply_downloads_list(vec![progress.clone()]));
        assert_eq!(app.downloads.len(), 1);
        assert_eq!(app.downloads[0].progress_label, "50%");
        assert!(!app.downloads[0].is_paused);

        progress.status = DownloadStatus::Completed;
        progress.progress = 1.0;
        assert!(app.apply_downloads_list(vec![progress.clone()]));
        assert_eq!(app.downloads[0].progress_label, "100%");
        assert!(app.status_banner().contains("Downloaded \"Test Track\""));

        // Re-observing the same completed record must not re-trigger completion.
        app.status_banner = "unchanged".into();
        assert!(!app.apply_downloads_list(vec![progress]));
        assert_eq!(app.status_banner(), "unchanged");

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn native_app_surfaces_failed_download_error_once() {
        let tmp = std::env::temp_dir().join(format!("auralis_dl_fail_test_{}", Uuid::new_v4()));
        std::fs::create_dir_all(&tmp).unwrap();

        let mut app = NativeAuralisApp::new(&tmp).expect("NativeAuralisApp::new");
        let mut progress = DownloadProgress::new(
            "https://example.invalid/a.mp3".into(),
            "Broken Track".into(),
            AudioFormat::Mp3,
        );
        progress.status = DownloadStatus::Downloading;
        assert!(!app.apply_downloads_list(vec![progress.clone()]));
        assert_eq!(app.downloads[0].status_label, "unknown · downloading");

        progress.status = DownloadStatus::Failed;
        progress.error = Some("HTTP 404 Not Found [example.invalid] body: nope".into());
        assert!(!app.apply_downloads_list(vec![progress.clone()]));
        assert_eq!(
            app.downloads[0].status_label,
            "unknown · failed — HTTP 404 Not Found [example.invalid] body: nope"
        );
        assert!(app
            .status_banner()
            .contains("Download failed \"Broken Track\": HTTP 404 Not Found"));

        app.status_banner = "unchanged".into();
        assert!(!app.apply_downloads_list(vec![progress]));
        assert_eq!(app.status_banner(), "unchanged");

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn download_input_detects_youtube_and_direct_https_urls() {
        let parsed = classify_download_input("https://www.youtube.com/watch?v=dQw4w9WgXcQ");
        assert_eq!(
            parsed,
            DownloadInput::YouTube {
                video_id: "dQw4w9WgXcQ".into(),
                url: "https://www.youtube.com/watch?v=dQw4w9WgXcQ".into(),
            }
        );
        let request =
            build_youtube_download_request("https://www.youtube.com/watch?v=dQw4w9WgXcQ".into());
        assert_eq!(request.platform.as_deref(), Some("youtube"));
        assert!(request.title.is_empty());

        let short = classify_download_input("https://youtu.be/dQw4w9WgXcQ?t=42");
        assert_eq!(
            short,
            DownloadInput::YouTube {
                video_id: "dQw4w9WgXcQ".into(),
                url: "https://www.youtube.com/watch?v=dQw4w9WgXcQ".into(),
            }
        );

        match classify_download_input("https://www.youtube.com/playlist?list=PL123") {
            DownloadInput::Rejected(message) => assert!(message.contains("video id")),
            other => panic!("playlist URL should be rejected, got {other:?}"),
        }

        assert_eq!(
            classify_download_input("https://example.com/audio/track.mp3"),
            DownloadInput::Direct {
                url: "https://example.com/audio/track.mp3".into(),
                title: "track.mp3".into(),
            }
        );
        match classify_download_input("http://example.com/track.mp3") {
            DownloadInput::Rejected(message) => assert!(message.contains("HTTPS")),
            other => panic!("http URL should be rejected, got {other:?}"),
        }
        match classify_download_input("not a url") {
            DownloadInput::Rejected(message) => assert!(message.contains("Paste a direct")),
            other => panic!("plain text should be rejected, got {other:?}"),
        }
    }

    #[test]
    fn native_app_rejects_invalid_download_input_without_network() {
        let tmp = std::env::temp_dir().join(format!("auralis_dl_input_test_{}", Uuid::new_v4()));
        std::fs::create_dir_all(&tmp).unwrap();

        let mut app = NativeAuralisApp::new(&tmp).expect("NativeAuralisApp::new");
        app.search.text = "not a url".into();
        app.handle_event(UiEvent::StartDownload);
        assert!(app.status_banner().contains("Paste a direct"));
        assert!(app.downloads.is_empty());

        app.search.text = "   ".into();
        app.handle_event(UiEvent::SearchYouTube);
        assert!(app.status_banner().contains("Type a query"));
        assert!(!app.youtube_search_in_flight);
        assert_eq!(app.youtube_result_count(), 0);

        // Unknown YouTube result ids are ignored without launching anything.
        app.handle_event(UiEvent::DownloadYouTubeResult { id: 999_999 });
        assert!(app.downloads.is_empty());

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn youtube_search_result_populates_native_rows_and_panel_state() {
        let tmp = std::env::temp_dir().join(format!("auralis_yt_search_test_{}", Uuid::new_v4()));
        std::fs::create_dir_all(&tmp).unwrap();

        let mut app = NativeAuralisApp::new(&tmp).expect("NativeAuralisApp::new");
        app.handle_event(UiEvent::SelectNav { id: 2 });
        app.youtube_search_in_flight = true;

        let payload = serde_json::json!([
            {
                "id": "dQw4w9WgXcQ",
                "title": "Never Gonna Give You Up",
                "channel": "Rick Astley",
                "duration": 213,
                "duration_text": "3:33",
                "url": "https://www.youtube.com/watch?v=dQw4w9WgXcQ"
            },
            {
                "id": "abc123",
                "title": "Instrumental Loop",
                "duration": 65
            }
        ]);
        app.apply_youtube_search_result("rick", Ok(payload));

        assert!(!app.youtube_search_in_flight);
        assert_eq!(app.youtube_result_count(), 2);
        assert_eq!(app.youtube_results[0].video_id, "dQw4w9WgXcQ");
        assert_eq!(app.youtube_results[0].title, "Never Gonna Give You Up");
        assert_eq!(app.youtube_results[0].channel, "Rick Astley");
        assert_eq!(app.youtube_results[0].duration, "3:33");
        assert_eq!(
            app.youtube_results[1].url,
            "https://www.youtube.com/watch?v=abc123"
        );
        assert_eq!(app.youtube_results[1].channel, "YouTube");
        assert_eq!(app.youtube_results[1].duration, "1:05");
        assert_ne!(app.youtube_results[0].id, app.youtube_results[1].id);
        assert!(app.status_banner().contains("Found 2 YouTube results"));

        let mut atlas = FontAtlas::new(512, 512);
        let mut renderer = ZGraphicsRenderer::new(MockBackend::new());
        let mut frame = UiFrame::new(1280.0, 800.0, 1.0);
        frame.begin_frame(1280.0, 800.0, 1.0);
        let _ = app.step_frame(&mut frame, &mut atlas, &[]);
        let stats = renderer
            .render_frame(&frame, &mut atlas)
            .expect("render YouTube search results");
        assert!(stats.vertex_count > 0);
        assert!(stats.batch_count > 0);

        app.apply_youtube_search_result("broken", Ok(serde_json::json!({"not": "an array"})));
        assert_eq!(app.youtube_result_count(), 0);
        assert!(app.status_banner().contains("YouTube search failed"));

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn po_token_harvest_uses_webview_host_and_caches_token() {
        let tmp = std::env::temp_dir().join(format!("auralis_po_harvest_test_{}", Uuid::new_v4()));
        std::fs::create_dir_all(&tmp).unwrap();

        let mut app = NativeAuralisApp::new(&tmp).expect("NativeAuralisApp::new");
        let mock = Arc::new(MockDownloadWebViewHost::new(Ok(HarvestedPoToken {
            video_id: "dQw4w9WgXcQ".into(),
            po_token: "mock-pot-token".into(),
            visitor_data: Some("mock-visitor".into()),
            source: "mock-host".into(),
        })));
        app.download_webview_host = mock.clone();
        app.search.text = "https://www.youtube.com/watch?v=dQw4w9WgXcQ".into();

        app.handle_event(UiEvent::HarvestPoToken);
        assert!(
            pump_until(&mut app, Duration::from_secs(5), |app| {
                app.status_banner().contains("Harvested PO token")
            }),
            "harvest should complete through the mock host; banner: {}",
            app.status_banner()
        );

        let requests = mock.requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(
            requests[0].resolve_video_id().expect("valid video id"),
            "dQw4w9WgXcQ"
        );
        let cached = app
            .po_token_service()
            .cached(DEFAULT_CLIENT_NAME)
            .expect("token lookup")
            .expect("token cached");
        assert_eq!(cached.po_token, "mock-pot-token");
        assert_eq!(cached.visitor_data, "mock-visitor");

        // An unavailable host must be surfaced rather than panicking.
        let unavailable = Arc::new(MockDownloadWebViewHost::unavailable("no WebView backend"));
        app.download_webview_host = unavailable;
        app.handle_event(UiEvent::HarvestPoToken);
        assert!(app.status_banner().contains("PO-token harvest unavailable"));

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn native_app_playlist_management_renames_reorders_and_removes_tracks() {
        let tmp = std::env::temp_dir().join(format!("auralis_pl_manage_test_{}", Uuid::new_v4()));
        std::fs::create_dir_all(&tmp).unwrap();

        let mut app = NativeAuralisApp::new(&tmp).expect("NativeAuralisApp::new");
        let t1 = Track::new(
            "Alpha".into(),
            "/music/alpha.mp3".into(),
            120,
            AudioFormat::Mp3,
        );
        let t2 = Track::new(
            "Beta".into(),
            "/music/beta.mp3".into(),
            180,
            AudioFormat::Mp3,
        );
        let mut playlist = Playlist::new("Evening Mix".into());
        playlist.track_ids = vec![t1.id, t2.id];
        app.rt
            .block_on(async {
                app.track_repo.insert(&t1).await?;
                app.track_repo.insert(&t2).await?;
                app.playlist_repo.insert(&playlist).await?;
                Ok::<(), Box<dyn std::error::Error + Send + Sync>>(())
            })
            .expect("seed sqlite");
        app.reload_from_db();
        assert_eq!(app.playlist_count(), 1);

        app.handle_event(UiEvent::SelectPlaylist { id: 101 });
        let row_id = |app: &NativeAuralisApp, id: Uuid| {
            app.catalog
                .iter()
                .find(|row| row.track_uuid == id)
                .expect("track row")
                .id
        };

        let order: Vec<Uuid> = app
            .filtered_indices()
            .iter()
            .map(|&idx| app.catalog[idx].track_uuid)
            .collect();
        assert_eq!(order, vec![t1.id, t2.id]);

        // Move first track down, then back up.
        app.handle_event(UiEvent::MovePlaylistTrackDown {
            id: row_id(&app, t1.id),
        });
        assert_eq!(app.playlists[0].track_ids, vec![t2.id, t1.id]);
        let order: Vec<Uuid> = app
            .filtered_indices()
            .iter()
            .map(|&idx| app.catalog[idx].track_uuid)
            .collect();
        assert_eq!(order, vec![t2.id, t1.id]);
        let persisted = app
            .rt
            .block_on(app.playlist_repo.find_by_id(playlist.id))
            .unwrap()
            .expect("playlist persisted");
        assert_eq!(persisted.track_ids, vec![t2.id, t1.id]);

        app.handle_event(UiEvent::MovePlaylistTrackUp {
            id: row_id(&app, t1.id),
        });
        assert_eq!(app.playlists[0].track_ids, vec![t1.id, t2.id]);

        // Moving the first track up is a no-op.
        app.handle_event(UiEvent::MovePlaylistTrackUp {
            id: row_id(&app, t1.id),
        });
        assert_eq!(app.playlists[0].track_ids, vec![t1.id, t2.id]);

        // Rename from the top input bar.
        app.search.text = "Late Night Mix".into();
        app.handle_event(UiEvent::RenameActivePlaylist);
        assert_eq!(app.playlists[0].name, "Late Night Mix");
        assert_eq!(app.active_playlist, 101);
        assert!(app.search.text.is_empty());
        assert!(app.status_banner().contains("Renamed playlist"));
        let persisted = app
            .rt
            .block_on(app.playlist_repo.find_by_id(playlist.id))
            .unwrap()
            .expect("playlist persisted");
        assert_eq!(persisted.name, "Late Night Mix");

        // Empty rename input must not clobber the playlist name.
        app.search.text = "   ".into();
        app.handle_event(UiEvent::RenameActivePlaylist);
        assert_eq!(app.playlists[0].name, "Late Night Mix");
        assert!(app.status_banner().contains("Type a new playlist name"));
        app.search.text.clear();

        // Remove a track from the active playlist.
        app.handle_event(UiEvent::RemoveFromPlaylist {
            id: row_id(&app, t1.id),
        });
        assert_eq!(app.playlists[0].track_ids, vec![t2.id]);
        let order: Vec<Uuid> = app
            .filtered_indices()
            .iter()
            .map(|&idx| app.catalog[idx].track_uuid)
            .collect();
        assert_eq!(order, vec![t2.id]);
        let persisted = app
            .rt
            .block_on(app.playlist_repo.find_by_id(playlist.id))
            .unwrap()
            .expect("playlist persisted");
        assert_eq!(persisted.track_ids, vec![t2.id]);
        assert!(app.status_banner().contains("Removed \"Alpha\""));

        // Playlist view with per-row controls renders cleanly.
        let mut atlas = FontAtlas::new(512, 512);
        let mut renderer = ZGraphicsRenderer::new(MockBackend::new());
        let mut frame = UiFrame::new(1280.0, 800.0, 1.0);
        frame.begin_frame(1280.0, 800.0, 1.0);
        let _ = app.step_frame(&mut frame, &mut atlas, &[]);
        let stats = renderer
            .render_frame(&frame, &mut atlas)
            .expect("render playlist view");
        assert!(stats.vertex_count > 0);

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn native_app_settings_toggles_system_downloads_and_persists_scan_path() {
        let tmp = std::env::temp_dir().join(format!("auralis_cfg_parity_test_{}", Uuid::new_v4()));
        std::fs::create_dir_all(&tmp).unwrap();

        let mut app = NativeAuralisApp::new(&tmp).expect("NativeAuralisApp::new");
        let initial_system_downloads = app.settings().downloads.use_system_downloads;

        app.handle_event(UiEvent::ToggleSystemDownloads);
        assert_eq!(
            app.settings().downloads.use_system_downloads,
            !initial_system_downloads
        );
        assert!(app.status_banner().contains("System downloads"));
        app.handle_event(UiEvent::SaveSettings);

        let reloaded = Settings::load_from_path(app.config_path()).expect("reload settings.toml");
        assert_eq!(
            reloaded.downloads.use_system_downloads,
            !initial_system_downloads
        );

        // Add a scan path from the top input bar and persist it.
        let extra_dir = tmp.join("extra_music");
        std::fs::create_dir_all(&extra_dir).unwrap();
        let extra_str = extra_dir.display().to_string();
        app.search.text = extra_str.clone();
        app.handle_event(UiEvent::AddScanPath);
        assert!(app.settings().library.scan_paths.contains(&extra_dir));
        assert!(app.search.text.is_empty());
        assert!(app.status_banner().contains("Added scan path"));
        let reloaded = Settings::load_from_path(app.config_path()).expect("reload settings.toml");
        assert!(reloaded.library.scan_paths.contains(&extra_dir));

        // Duplicate paths are rejected without growing the list.
        let before = app.settings().library.scan_paths.len();
        app.search.text = extra_str.clone();
        app.handle_event(UiEvent::AddScanPath);
        assert_eq!(app.settings().library.scan_paths.len(), before);
        assert!(app.status_banner().contains("already configured"));

        // Non-directory input is rejected.
        let missing = tmp.join("does_not_exist").display().to_string();
        app.search.text = missing;
        app.handle_event(UiEvent::AddScanPath);
        assert!(app.status_banner().contains("is not a folder"));

        // ScanLibrary with an override folder also persists it to settings.
        let scanned_dir = tmp.join("scan_target");
        std::fs::create_dir_all(&scanned_dir).unwrap();
        app.search.text = scanned_dir.display().to_string();
        app.handle_event(UiEvent::ScanLibrary);
        assert!(app.settings().library.scan_paths.contains(&scanned_dir));
        let reloaded = Settings::load_from_path(app.config_path()).expect("reload settings.toml");
        assert!(reloaded.library.scan_paths.contains(&scanned_dir));
        assert!(
            pump_until(&mut app, Duration::from_secs(5), |app| {
                app.status_banner().contains("Library scan complete")
            }),
            "async scan should finish; banner: {}",
            app.status_banner()
        );

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn native_app_completes_pairing_and_connects_peer_from_top_bar() {
        let tmp = std::env::temp_dir().join(format!("auralis_sync_parity_test_{}", Uuid::new_v4()));
        std::fs::create_dir_all(&tmp).unwrap();

        let mut app = NativeAuralisApp::new(&tmp).expect("NativeAuralisApp::new");
        app.handle_event(UiEvent::SelectNav { id: 6 });

        // Empty inputs are validated before touching the sync service.
        app.search.text = "   ".into();
        app.handle_event(UiEvent::CompletePairing);
        assert!(app.status_banner().contains("Enter the pairing PIN"));
        app.handle_event(UiEvent::ConnectPeer);
        assert!(app.status_banner().contains("Paste a pairing ticket"));
        app.search.text.clear();

        app.handle_event(UiEvent::StartPairing);
        assert!(
            pump_until(&mut app, Duration::from_secs(10), |app| {
                !app.pairing_pin().is_empty()
            }),
            "pairing PIN should be generated; banner: {}",
            app.status_banner()
        );
        let pin = app.pairing_pin().to_string();
        assert_eq!(pin.len(), 6);
        assert!(app.pairing_code().contains(&pin));

        // Wrong PIN fails and does not create a paired device.
        let wrong_pin = if pin == "000000" { "111111" } else { "000000" };
        app.search.text = wrong_pin.into();
        app.handle_event(UiEvent::CompletePairing);
        assert!(
            pump_until(&mut app, Duration::from_secs(10), |app| {
                app.status_banner().contains("Pairing failed")
            }),
            "wrong PIN should surface an error; banner: {}",
            app.status_banner()
        );
        assert_eq!(app.paired_device_count(), 0);

        // Correct PIN completes pairing and persists the device.
        app.search.text = pin.clone();
        app.handle_event(UiEvent::CompletePairing);
        assert!(
            pump_until(&mut app, Duration::from_secs(10), |app| {
                app.paired_device_count() == 1
            }),
            "correct PIN should pair a device; banner: {}",
            app.status_banner()
        );
        assert!(app.status_banner().contains("Paired with"));
        assert!(app.pairing_code().is_empty());
        assert!(app.search.text.is_empty());
        let devices = app
            .rt
            .block_on(app.sync_repo.get_paired_devices())
            .expect("load paired devices");
        assert_eq!(devices.len(), 1);

        // Connect Peer dispatches to the application sync service and reports a result.
        app.search.text = "peer-address-demo".into();
        app.handle_event(UiEvent::ConnectPeer);
        assert!(
            pump_until(&mut app, Duration::from_secs(10), |app| {
                let banner = app.status_banner();
                banner.starts_with("Connected to peer") || banner.starts_with("Connect peer failed")
            }),
            "connect peer should resolve to a banner; banner: {}",
            app.status_banner()
        );

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    #[ignore = "live network: resolves and downloads a YouTube track end-to-end"]
    fn native_app_live_youtube_download_ingests_into_library() {
        let url = std::env::var("PROBE_URL")
            .unwrap_or_else(|_| "https://www.youtube.com/watch?v=jNQXAC9IVRw".to_string());
        let tmp = std::env::temp_dir().join(format!("auralis_live_app_{}", Uuid::new_v4()));
        std::fs::create_dir_all(&tmp).unwrap();

        let mut app = NativeAuralisApp::new(&tmp).expect("NativeAuralisApp::new");
        assert_eq!(app.track_count(), 0);
        app.search.text = url;
        app.handle_event(UiEvent::StartDownload);

        let ok = pump_until(&mut app, Duration::from_secs(300), |app| {
            app.track_count() >= 1 && app.status_banner().contains("library scan complete")
        });
        let banner = app.status_banner().to_string();
        let downloads_dir = tmp.join("downloads");
        let files: Vec<_> = std::fs::read_dir(&downloads_dir)
            .map(|rd| {
                rd.filter_map(|e| e.ok())
                    .map(|e| (e.file_name(), e.metadata().map(|m| m.len()).unwrap_or(0)))
                    .collect()
            })
            .unwrap_or_default();
        assert!(
            ok,
            "native download should complete and scan into SQLite; banner={banner:?} tracks={} files={files:?}",
            app.track_count()
        );
        let tracks = app
            .rt
            .block_on(app.track_repo.find_all(TrackFilter::default()))
            .expect("load tracks");
        assert_eq!(tracks.len(), 1);
        assert!(
            tracks[0].title.to_lowercase().contains("zoo") || !tracks[0].title.is_empty(),
            "ingested track must have metadata: {:?}",
            tracks[0]
        );
        assert!(
            std::path::Path::new(&tracks[0].file_path).exists(),
            "ingested track file must exist on disk: {}",
            tracks[0].file_path
        );

        let _ = std::fs::remove_dir_all(&tmp);
    }
}
