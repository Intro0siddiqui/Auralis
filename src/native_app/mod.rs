//! Native Tauri-free Auralis v2 application shell powered by `aur-ui` + `z-graphics`.
//!
//! Wires the real Auralis domain and infrastructure layers (`Database`,
//! `SqliteTrackRepository`, `SqlitePlaylistRepository`, `SqliteSettingsRepository`,
//! `SqliteSyncRepository`, `PoTokenCache`, `PoTokenHarvester`, `AudioPlayer`,
//! `Downloader`, `DesktopScanner`, `Settings`, `Discovery`, `SyncService`)
//! directly to the AOT-compiled `auralis_shell.aui` view without any Tauri
//! runtime or WebView.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use aur_ui::atlas::FontAtlas;
use aur_ui::renderer::{MockBackend, ZGraphicsRenderer};
use aur_ui::runtime::{
    clamp_scroll_y, virtual_window, KeyEvent, RawHitEvent, TextInputState, TextMeasurer, UiFrame,
    UiInputState, NO_NODE,
};
use aur_ui::window::{ImeVisibilityTracker, WindowConfig, WindowEvent};
use tracing::{info, warn};
use uuid::Uuid;

use crate::domain::models::{
    AudioFormat, DownloadStatus, PairedDevice, Playlist, RepeatMode, Settings, ThemeMode, Track,
    TrackFilter,
};
use crate::domain::repositories::{PlaylistRepository, TrackRepository};
use crate::domain::services::SyncService;
use crate::infrastructure::database::repositories::{
    SqlitePlaylistRepository, SqliteSettingsRepository, SqliteSyncRepository, SqliteTrackRepository,
};
use crate::infrastructure::database::Database;
use crate::infrastructure::filesystem::DesktopScanner;
use crate::infrastructure::media::downloader::StreamDownload;
use crate::infrastructure::media::{AudioPlayer, Downloader, PoTokenCache, PoTokenHarvester};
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
    pub settings_theme_label: &'a str,
    pub settings_gapless: bool,
    pub settings_normalize: bool,
    pub settings_auto_import: bool,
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
    downloader: Downloader,
    player: Option<Arc<AudioPlayer>>,
    discovery: Option<Discovery>,
    sync_service: Option<SyncService>,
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
    paired_devices: Vec<PairedDeviceRow>,
    sync_status_label: String,
    pairing_code: String,
    pairing_ticket: String,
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
        let downloader = Downloader::new(download_dir);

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

        let nav_items = vec![
            NavItem { id: 1, label: "Home".into() },
            NavItem { id: 2, label: "Search".into() },
            NavItem { id: 3, label: "Library".into() },
            NavItem { id: 4, label: "Downloads".into() },
            NavItem { id: 5, label: "Settings".into() },
            NavItem { id: 6, label: "Sync".into() },
        ];

        let mut app = Self {
            rt,
            db,
            track_repo,
            playlist_repo,
            settings_repo,
            sync_repo,
            po_token_cache,
            po_token_harvester,
            downloader,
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
            paired_devices: Vec::new(),
            sync_status_label: "Iroh P2P idle — open Sync or click Start Pairing".into(),
            pairing_code: String::new(),
            pairing_ticket: String::new(),
            status_banner: String::new(),
            search: TextInputState::new("Search library, enter playlist name, or paste audio URL..."),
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

    /// Refresh active download rows from `Downloader`.
    pub fn refresh_downloads(&mut self) {
        let active = self.rt.block_on(self.downloader.list_active());
        self.downloads = active
            .into_iter()
            .enumerate()
            .map(|(idx, d)| {
                let id = 10_000 + (idx as u64) + 1;
                let pct = (d.progress.clamp(0.0, 1.0) * 100.0).round() as u32;
                DownloadRow {
                    id,
                    download_uuid: d.id,
                    pause_btn_id: 20_000 + (idx as u64) + 1,
                    cancel_btn_id: 30_000 + (idx as u64) + 1,
                    title: d.title,
                    status_label: format!("{} · {}", d.platform, d.status),
                    progress_label: format!("{}%", pct),
                    is_paused: d.status == DownloadStatus::Paused,
                }
            })
            .collect();
    }

    /// Lazily initialize the Iroh `Discovery` + `SyncService` stack.
    fn ensure_sync_service(&mut self) {
        if self.sync_service.is_some() {
            return;
        }
        let secret_key = self.db.get_or_create_node_secret_key().ok();
        let port = 54521;
        let discovery = match secret_key {
            Some(key) => Discovery::with_secret_key(key, port),
            None => Discovery::new(port),
        };
        if let Err(e) = self.rt.block_on(discovery.start()) {
            warn!(error = %e, "Iroh P2P discovery start returned error; sync running in offline mode");
        }
        let sync_engine = Arc::new(discovery.sync_engine());
        let service = SyncService::new(
            self.settings_repo.clone(),
            self.sync_repo.clone(),
            sync_engine,
        );
        if let Err(e) = self.rt.block_on(service.init()) {
            warn!(error = %e, "SyncService::init failed");
        }
        self.discovery = Some(discovery);
        self.sync_service = Some(service);
    }

    /// Refresh paired devices and sync status from `SyncService`.
    pub fn refresh_sync(&mut self) {
        self.ensure_sync_service();
        if let Some(ref svc) = self.sync_service {
            let devices: Vec<PairedDevice> = self.rt.block_on(svc.get_paired_devices());
            let status = self.rt.block_on(svc.get_sync_status());
            self.sync_status_label = format!(
                "{} · {} connected · {} pending changes",
                if status.is_syncing { "Syncing" } else { "Ready" },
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
        let paths: Vec<PathBuf> = match override_path {
            Some(p) => {
                if !self.settings.library.scan_paths.contains(&p) {
                    self.settings.library.scan_paths.push(p.clone());
                }
                vec![p]
            }
            None => self.settings.library.scan_paths.clone(),
        };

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

    pub fn status_banner(&self) -> &str {
        &self.status_banner
    }

    pub fn playing_track_id(&self) -> u64 {
        self.playing_track_id
    }

    pub fn is_playing(&self) -> bool {
        self.is_playing
    }

    fn filtered_indices(&self) -> Vec<usize> {
        let q = self.search.text.trim().to_ascii_lowercase();
        let active_playlist_tracks: Option<&[Uuid]> = if self.active_playlist >= 101 {
            let pidx = (self.active_playlist - 101) as usize;
            self.playlists.get(pidx).map(|p| p.track_ids.as_slice())
        } else {
            None
        };

        self.catalog
            .iter()
            .enumerate()
            .filter(|(_, t)| {
                if let Some(ids) = active_playlist_tracks {
                    if !ids.contains(&t.track_uuid) {
                        return false;
                    }
                }
                if q.is_empty() {
                    true
                } else {
                    t.title.to_ascii_lowercase().contains(&q)
                        || t.artist.to_ascii_lowercase().contains(&q)
                        || t.album.to_ascii_lowercase().contains(&q)
                }
            })
            .map(|(i, _)| i)
            .collect()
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
            UiEvent::ScanLibrary => {
                let candidate = self.search.text.trim();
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
                self.scan_library(override_dir);
            }
            UiEvent::StartDownload => {
                let url = self.search.text.trim().to_string();
                if url.starts_with("http://") || url.starts_with("https://") {
                    let title = url
                        .rsplit('/')
                        .next()
                        .filter(|s| !s.is_empty())
                        .unwrap_or("Audio Download")
                        .to_string();
                    let req = StreamDownload {
                        stream_url: url,
                        title: title.clone(),
                        artist: None,
                        album: None,
                        platform: "direct".into(),
                        format: AudioFormat::Mp3,
                        ext: "mp3".into(),
                        total_bytes: None,
                        thumbnail: None,
                        headers: None,
                        expected_duration_secs: None,
                    };
                    match self.rt.block_on(self.downloader.download(req)) {
                        Ok(_id) => {
                            self.search.text.clear();
                            self.search.cursor = 0;
                            self.refresh_downloads();
                            self.status_banner = format!("Queued download \"{title}\"");
                        }
                        Err(e) => {
                            self.status_banner = format!("Download error: {e}");
                        }
                    }
                } else {
                    self.status_banner =
                        "Paste a direct http:// or https:// audio stream URL in the top bar first"
                            .into();
                }
            }
            UiEvent::RefreshDownloads => {
                self.refresh_downloads();
                self.status_banner = format!("{} active downloads", self.downloads.len());
            }
            UiEvent::ToggleDownloadPause { id } => {
                if let Some(row) = self.downloads.iter().find(|d| d.id == id).cloned() {
                    let res = if row.is_paused {
                        self.rt.block_on(self.downloader.resume(row.download_uuid))
                    } else {
                        self.rt.block_on(self.downloader.pause(row.download_uuid))
                    };
                    if let Err(e) = res {
                        self.status_banner = format!("Download toggle failed: {e}");
                    }
                    self.refresh_downloads();
                }
            }
            UiEvent::CancelDownload { id } => {
                if let Some(row) = self.downloads.iter().find(|d| d.id == id).cloned() {
                    if let Err(e) = self.rt.block_on(self.downloader.cancel(row.download_uuid)) {
                        self.status_banner = format!("Cancel failed: {e}");
                    }
                    self.refresh_downloads();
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
                self.ensure_sync_service();
                if let Some(ref svc) = self.sync_service {
                    match self.rt.block_on(svc.start_pairing()) {
                        Ok(info) => {
                            self.pairing_code = format!("Pairing PIN: {}", info.pin);
                            self.pairing_ticket =
                                info.ticket.unwrap_or_else(|| info.qr_data.clone());
                            self.status_banner = "Pairing session active (QR + PIN ready)".into();
                        }
                        Err(e) => {
                            self.status_banner = format!("Pairing failed: {e}");
                        }
                    }
                }
            }
            UiEvent::RefreshSync => {
                self.refresh_sync();
                self.status_banner =
                    format!("Sync refreshed ({} paired devices)", self.paired_devices.len());
            }
            UiEvent::SyncDevice { id } => {
                self.ensure_sync_service();
                if let (Some(ref svc), Some(row)) = (
                    &self.sync_service,
                    self.paired_devices.iter().find(|d| d.id == id).cloned(),
                ) {
                    match self.rt.block_on(svc.sync_with_device(row.device_uuid)) {
                        Ok(()) => {
                            self.status_banner = format!("Synced with {}", row.name);
                        }
                        Err(e) => {
                            self.status_banner = format!("Sync with {} failed: {e}", row.name);
                        }
                    }
                    self.refresh_sync();
                }
            }
            UiEvent::UnpairDevice { id } => {
                self.ensure_sync_service();
                if let (Some(ref svc), Some(row)) = (
                    &self.sync_service,
                    self.paired_devices.iter().find(|d| d.id == id).cloned(),
                ) {
                    match self.rt.block_on(svc.unpair_device(row.device_uuid)) {
                        Ok(()) => {
                            self.status_banner = format!("Unpaired {}", row.name);
                        }
                        Err(e) => {
                            self.status_banner = format!("Unpair failed: {e}");
                        }
                    }
                    self.refresh_sync();
                }
            }
            UiEvent::FocusSearch => {
                self.search_focused = true;
            }
            UiEvent::ClearSearch => {
                self.search.text.clear();
                self.search.cursor = 0;
                self.scroll_y = 0.0;
            }
            UiEvent::ScrollTracks { delta_y } => {
                self.scroll_y = (self.scroll_y + delta_y).max(0.0);
            }
            UiEvent::PlayTrack { id } => {
                self.playing_track_id = id;
                self.is_playing = true;
                self.progress = 0.0;
                if let Some(idx) = self.catalog.iter().position(|t| t.id == id) {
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
                    let _ = self.rt.block_on(player.set_shuffle(self.shuffle));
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
                    let _ = self.rt.block_on(player.set_repeat_mode(self.repeat_mode));
                }
            }
            UiEvent::SeekTo { value } => {
                self.progress = value.clamp(0.0, 1.0);
                if let Some(ref player) = self.player {
                    if let Some(row) = self
                        .catalog
                        .iter()
                        .find(|t| t.id == self.playing_track_id)
                    {
                        let target_secs = (row.duration_secs as f64) * (self.progress as f64);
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
        let visible_tracks: Vec<TrackRow> = filtered[range]
            .iter()
            .map(|&idx| self.catalog[idx].clone())
            .collect();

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
            .map(|t| (t.title.as_str(), t.artist.as_str(), t.liked, t.duration_secs))
            .unwrap_or(("No track loaded", "Add music to your library", false, 0));

        let elapsed_secs = ((np_dur_secs as f32) * self.progress).round() as u32;
        let elapsed_label = format_mmss(elapsed_secs);
        let duration_label = format_mmss(np_dur_secs);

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
            settings_theme_label,
            settings_gapless: self.settings.audio.gapless_playback,
            settings_normalize: self.settings.audio.normalize_audio,
            settings_auto_import: self.settings.library.auto_import,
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
    use crate::domain::models::DeviceType;
    use crate::domain::repositories::SyncRepository;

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

        assert_eq!(app.paired_device_count(), 1);
        app.handle_event(UiEvent::StartPairing);
        assert!(
            app.pairing_code().starts_with("Pairing PIN:"),
            "StartPairing should populate PIN, got: {}",
            app.pairing_code()
        );
        let dev_row_id = app.paired_devices[0].id;
        app.handle_event(UiEvent::UnpairDevice { id: dev_row_id });
        assert_eq!(app.paired_device_count(), 0);

        let _ = std::fs::remove_dir_all(&tmp);
    }
}
