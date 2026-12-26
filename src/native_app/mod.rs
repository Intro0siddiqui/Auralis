//! Native Tauri-free Auralis v2 application shell powered by `aur-ui` + `z-graphics`.
//!
//! Wires the real Auralis domain and infrastructure layers (`Database`,
//! `SqliteTrackRepository`, `SqlitePlaylistRepository`, `PoTokenCache`,
//! `PoTokenHarvester`, `AudioPlayer`, `Downloader`, `Settings`) directly to the
//! AOT-compiled `auralis_shell.aui` view without any Tauri runtime or WebView.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use aur_ui::atlas::FontAtlas;
use aur_ui::renderer::{MockBackend, ZGraphicsRenderer};
use aur_ui::runtime::{
    clamp_scroll_y, virtual_window, KeyEvent, RawHitEvent, TextInputState, TextMeasurer, UiFrame, UiInputState,
    NO_NODE,
};
use aur_ui::window::{ImeVisibilityTracker, WindowConfig, WindowEvent};
use tracing::{info, warn};
use uuid::Uuid;

use crate::domain::models::{Playlist, RepeatMode, Settings, Track, TrackFilter};
use crate::domain::repositories::{PlaylistRepository, TrackRepository};
use crate::infrastructure::database::repositories::{
    SqlitePlaylistRepository, SqliteTrackRepository,
};
use crate::infrastructure::database::Database;
use crate::infrastructure::media::{AudioPlayer, Downloader, PoTokenCache, PoTokenHarvester};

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

pub struct ShellView<'a> {
    pub nav_items: &'a [NavItem],
    pub active_nav: u64,
    pub playlists: &'a [PlaylistItem],
    pub active_playlist: u64,
    pub query: &'a str,
    pub search_focused: bool,
    pub section_title: &'a str,
    pub track_count_label: &'a str,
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
    track_repo: SqliteTrackRepository,
    playlist_repo: SqlitePlaylistRepository,
    po_token_cache: PoTokenCache,
    po_token_harvester: Arc<PoTokenHarvester>,
    downloader: Downloader,
    player: Option<Arc<AudioPlayer>>,
    settings: Settings,
    data_dir: PathBuf,

    // Live UI state hydrated from SQLite + AudioPlayer
    nav_items: Vec<NavItem>,
    active_nav: u64,
    playlists: Vec<Playlist>,
    playlist_items: Vec<PlaylistItem>,
    active_playlist: u64,
    tracks: Vec<Track>,
    catalog: Vec<TrackRow>,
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

        let track_repo = SqliteTrackRepository::new(db.clone());
        let playlist_repo = SqlitePlaylistRepository::new(db.clone());

        let nav_items = vec![
            NavItem { id: 1, label: "Home".into() },
            NavItem { id: 2, label: "Search".into() },
            NavItem { id: 3, label: "Library".into() },
            NavItem { id: 4, label: "Downloads".into() },
            NavItem { id: 5, label: "Settings".into() },
        ];

        let mut app = Self {
            rt,
            db,
            track_repo,
            playlist_repo,
            po_token_cache,
            po_token_harvester,
            downloader,
            player,
            settings,
            data_dir,
            nav_items,
            active_nav: 3, // Library
            playlists: Vec::new(),
            playlist_items: Vec::new(),
            active_playlist: 0,
            tracks: Vec::new(),
            catalog: Vec::new(),
            search: TextInputState::new("Search tracks, artists, albums..."),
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

        if self.playing_track_id == 0 {
            if let Some(first) = self.catalog.first() {
                self.playing_track_id = first.id;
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

    pub fn ime_visible(&self) -> bool {
        self.ime.is_visible()
    }

    pub fn track_count(&self) -> usize {
        self.catalog.len()
    }

    pub fn playlist_count(&self) -> usize {
        self.playlists.len()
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

    /// Dispatch a single typed `UiEvent` against the real SQLite + AudioPlayer backend.
    pub fn handle_event(&mut self, event: UiEvent) {
        self.events_dispatched += 1;
        match event {
            UiEvent::SelectNav { id } => {
                self.active_nav = id;
                self.active_playlist = 0;
                self.scroll_y = 0.0;
            }
            UiEvent::SelectPlaylist { id } => {
                self.active_playlist = id;
                self.scroll_y = 0.0;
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

        let section_title = if !self.search.text.trim().is_empty() {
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
        let track_count_label = format!("{} tracks", total);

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
            section_title,
            track_count_label: &track_count_label,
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
    ///   (`auralis <ui_sdf.vert.spv> <ui_sdf.frag.spv>` or default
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
                .unwrap_or_else(|| PathBuf::from("shaders/ui_sdf.vert.spv"));
            let frag_path = args
                .get(2)
                .map(PathBuf::from)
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
    use crate::domain::models::AudioFormat;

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

        // Select t1 and toggle favorite -> must persist to SQLite!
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

        // Search filter reduces visible rows to 1 and activates IME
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
}
