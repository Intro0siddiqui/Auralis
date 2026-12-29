//! Auralis v2 native shell runner powered by `auralis_shell.aui` + `crates/aur-ui`.
//!
//! - Default features (`cargo run --example auralis_window`): runs a 4-frame
//!   headless dry-run with `MockBackend` + `WindowEventQueue`, verifying
//!   virtualized 200-track scrolling, live search filtering, and player-bar
//!   controls.
//! - With `--features link-zgraphics`:
//!   `auralis_window <ui_sdf.vert.spv> <ui_sdf.frag.spv>` opens a real
//!   `z-graphics` window rendering `auralis_shell.aui`.

use aur_ui::atlas::FontAtlas;
use aur_ui::runtime::{
    clamp_scroll_y, virtual_window, TextInputState, TextMeasurer, UiFrame, UiInputState, NO_NODE,
};
use aur_ui::window::{WindowConfig, WindowEvent};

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
    include!("generated/auralis_shell_gen.rs");
}

use shell_ui::{build_auralis_shell, dispatch_ui_event, UiEvent};

const TRACK_ROW_STRIDE: f32 = 60.0; // 56px row + 4px gap
const LIST_OVERSCAN: usize = 3;

struct AuralisShellApp {
    nav_items: Vec<NavItem>,
    active_nav: u64,
    playlists: Vec<PlaylistItem>,
    active_playlist: u64,
    catalog: Vec<TrackRow>,
    search: TextInputState,
    search_focused: bool,
    scroll_y: f32,
    playing_track_id: u64,
    is_playing: bool,
    shuffle: bool,
    repeat: bool,
    progress: f32,
    volume: f32,
    input: UiInputState,
    hits: Vec<aur_ui::runtime::RawHitEvent>,
    events_dispatched: usize,
    ime: aur_ui::window::ImeVisibilityTracker,
}

impl AuralisShellApp {
    fn new() -> Self {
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
        ];
        let playlists = vec![
            PlaylistItem {
                id: 101,
                name: "Late Night Piano".into(),
            },
            PlaylistItem {
                id: 102,
                name: "Lo-Fi Focus".into(),
            },
            PlaylistItem {
                id: 103,
                name: "Liked Songs".into(),
            },
        ];
        let seed_titles = [
            ("Nuvole Bianche", "Ludovico Einaudi", "Una Mattina", 357),
            ("River Flows in You", "Yiruma", "First Love", 188),
            ("Clair de Lune", "Claude Debussy", "Suite Bergamasque", 302),
            ("Midnight Synthwave", "Auralis Radio", "Night Drive", 244),
            ("Rainy Piano Study", "Sora Takahashi", "Quiet Rooms", 215),
        ];
        let mut catalog = Vec::with_capacity(200);
        for i in 0..200u64 {
            let (t, a, alb, secs) = seed_titles[(i as usize) % seed_titles.len()];
            catalog.push(TrackRow {
                id: 1000 + i,
                cover_tex: 10 + (i as u32 % 4),
                title: format!("{t} #{:03}", i + 1),
                artist: a.into(),
                album: alb.into(),
                duration: format_mmss(secs),
                duration_secs: secs,
                liked: i % 7 == 0,
            });
        }
        Self {
            nav_items,
            active_nav: 3, // Library
            playlists,
            active_playlist: 0,
            catalog,
            search: TextInputState::new("Search tracks, artists, or paste YouTube URL..."),
            search_focused: false,
            scroll_y: 0.0,
            playing_track_id: 1000,
            is_playing: true,
            shuffle: false,
            repeat: false,
            progress: 0.34,
            volume: 0.80,
            input: UiInputState::default(),
            hits: Vec::new(),
            events_dispatched: 0,
            ime: aur_ui::window::ImeVisibilityTracker::new(),
        }
    }

    fn filtered_tracks(&self) -> Vec<TrackRow> {
        let q = self.search.text.trim().to_ascii_lowercase();
        self.catalog
            .iter()
            .filter(|t| {
                if self.active_playlist == 103 && !t.liked {
                    return false;
                }
                if q.is_empty() {
                    return true;
                }
                t.title.to_ascii_lowercase().contains(&q)
                    || t.artist.to_ascii_lowercase().contains(&q)
                    || t.album.to_ascii_lowercase().contains(&q)
            })
            .cloned()
            .collect()
    }

    fn step_frame(
        &mut self,
        frame: &mut UiFrame,
        measurer: &mut dyn TextMeasurer,
        events: &[WindowEvent],
    ) -> usize {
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
                    self.input.key_events.push(aur_ui::runtime::KeyEvent {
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

        let filtered = self.filtered_tracks();
        let viewport_h = (frame.viewport_h - 190.0).max(120.0);
        let content_h = (filtered.len() as f32) * TRACK_ROW_STRIDE;
        self.scroll_y = clamp_scroll_y(self.scroll_y, content_h, viewport_h);

        let range = virtual_window(
            filtered.len(),
            TRACK_ROW_STRIDE,
            self.scroll_y,
            viewport_h,
            LIST_OVERSCAN,
        );
        let visible_count = range.len();
        let top_spacer_h = (range.start as f32) * TRACK_ROW_STRIDE;
        let bottom_spacer_h =
            ((filtered.len().saturating_sub(range.end)) as f32) * TRACK_ROW_STRIDE;

        let section_title = if !self.search.text.trim().is_empty() {
            "Search Results"
        } else if let Some(pl) = self.playlists.iter().find(|p| p.id == self.active_playlist) {
            pl.name.as_str()
        } else {
            self.nav_items
                .iter()
                .find(|n| n.id == self.active_nav)
                .map(|n| n.label.as_str())
                .unwrap_or("Library")
        };
        let track_count_label = format!("{} tracks", filtered.len());

        let current = self
            .catalog
            .iter()
            .find(|t| t.id == self.playing_track_id)
            .unwrap_or(&self.catalog[0]);
        let elapsed_secs = ((current.duration_secs as f32) * self.progress).round() as u32;
        let elapsed_label = format_mmss(elapsed_secs);

        let view = ShellView {
            nav_items: &self.nav_items,
            active_nav: self.active_nav,
            playlists: &self.playlists,
            active_playlist: self.active_playlist,
            query: &self.search.text,
            search_focused: self.search_focused,
            section_title,
            track_count_label: &track_count_label,
            scroll_y: self.scroll_y,
            top_spacer_h,
            bottom_spacer_h,
            visible_tracks: &filtered[range],
            playing_track_id: current.id,
            now_playing_cover_tex: current.cover_tex,
            now_playing_title: &current.title,
            now_playing_artist: &current.artist,
            now_playing_liked: current.liked,
            is_playing: self.is_playing,
            shuffle: self.shuffle,
            repeat: self.repeat,
            progress: self.progress,
            elapsed_label: &elapsed_label,
            duration_label: &current.duration,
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
            self.events_dispatched += 1;
            match dispatch_ui_event(raw) {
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
                    self.scroll_y = clamp_scroll_y(self.scroll_y + delta_y, content_h, viewport_h);
                }
                UiEvent::PlayTrack { id } => {
                    self.playing_track_id = id;
                    self.is_playing = true;
                    self.progress = 0.0;
                }
                UiEvent::ToggleLike => {
                    if let Some(t) = self
                        .catalog
                        .iter_mut()
                        .find(|t| t.id == self.playing_track_id)
                    {
                        t.liked = !t.liked;
                    }
                }
                UiEvent::ToggleShuffle => self.shuffle = !self.shuffle,
                UiEvent::PrevTrack => {
                    if let Some(idx) = self
                        .catalog
                        .iter()
                        .position(|t| t.id == self.playing_track_id)
                    {
                        let prev = if idx == 0 {
                            self.catalog.len() - 1
                        } else {
                            idx - 1
                        };
                        self.playing_track_id = self.catalog[prev].id;
                        self.progress = 0.0;
                    }
                }
                UiEvent::TogglePlayPause => self.is_playing = !self.is_playing,
                UiEvent::NextTrack => {
                    if let Some(idx) = self
                        .catalog
                        .iter()
                        .position(|t| t.id == self.playing_track_id)
                    {
                        let next = (idx + 1) % self.catalog.len();
                        self.playing_track_id = self.catalog[next].id;
                        self.progress = 0.0;
                    }
                }
                UiEvent::ToggleRepeat => self.repeat = !self.repeat,
                UiEvent::SeekTo { value } => self.progress = value.clamp(0.0, 1.0),
                UiEvent::SetVolume { value } => self.volume = value.clamp(0.0, 1.0),
            }
        }

        let _ = self.ime.sync_ime_visibility(self.search_focused);
        visible_count
    }
}

fn format_mmss(total_secs: u32) -> String {
    format!("{}:{:02}", total_secs / 60, total_secs % 60)
}

#[cfg(not(feature = "link-zgraphics"))]
fn main() {
    use aur_ui::renderer::{MockBackend, ZGraphicsRenderer};
    use aur_ui::window::WindowEventQueue;

    let cfg = WindowConfig {
        title: "Auralis v2".into(),
        ..WindowConfig::default()
    };
    let mut app = AuralisShellApp::new();
    let mut atlas = FontAtlas::new(512, 512);
    let mut renderer = ZGraphicsRenderer::new(MockBackend::new());
    renderer.set_clear_color(cfg.clear_rgba);
    let mut frame = UiFrame::new(cfg.width as f32, cfg.height as f32, 1.0);
    let mut queue = WindowEventQueue::new();

    // Frame 1: initial 200-track virtualized Library view
    frame.begin_frame(cfg.width as f32, cfg.height as f32, 1.0);
    let vis1 = app.step_frame(&mut frame, &mut atlas, &queue.drain_events());
    let s1 = renderer.render_frame(&frame, &mut atlas).expect("frame 1");
    assert!(
        vis1 < 25,
        "expected virtualized window < 25 rows, got {vis1}"
    );
    assert!(s1.atlas_uploaded);

    // Frame 2: wheel scroll down 240px inside the track list
    queue.push(WindowEvent::PointerMove { x: 500.0, y: 300.0 });
    queue.push(WindowEvent::Scroll { dx: 0.0, dy: 240.0 });
    frame.begin_frame(cfg.width as f32, cfg.height as f32, 1.0);
    let vis2 = app.step_frame(&mut frame, &mut atlas, &queue.drain_events());
    let s2 = renderer.render_frame(&frame, &mut atlas).expect("frame 2");
    assert!((app.scroll_y - 240.0).abs() < 0.01);
    let scroll_after_f2 = app.scroll_y;

    // Frame 3: focus search bar and type "Piano" (filters 200 -> 40 tracks)
    queue.push(WindowEvent::PointerButton {
        x: 340.0,
        y: 36.0,
        button: 1,
        pressed: true,
    });
    queue.push(WindowEvent::PointerButton {
        x: 340.0,
        y: 36.0,
        button: 1,
        pressed: false,
    });
    frame.begin_frame(cfg.width as f32, cfg.height as f32, 1.0);
    let _ = app.step_frame(&mut frame, &mut atlas, &queue.drain_events());
    assert!(app.search_focused);
    assert!(app.ime.is_visible());

    queue.push(WindowEvent::TextInput("Piano".into()));
    frame.begin_frame(cfg.width as f32, cfg.height as f32, 1.0);
    let vis4 = app.step_frame(&mut frame, &mut atlas, &queue.drain_events());
    let s4 = renderer.render_frame(&frame, &mut atlas).expect("frame 4");
    assert_eq!(app.search.text, "Piano");
    assert_eq!(app.filtered_tracks().len(), 40);
    assert_eq!(app.scroll_y, 0.0);

    println!(
        "frame 1: visible_rows={vis1}/200 vertices={} batches={} atlas_uploaded={}",
        s1.vertex_count, s1.batch_count, s1.atlas_uploaded
    );
    println!(
        "frame 2: scroll_y={:.0} visible_rows={vis2}/200 vertices={} batches={}",
        scroll_after_f2, s2.vertex_count, s2.batch_count
    );
    println!(
        "frame 4: query=\"{}\" filtered={}/200 visible_rows={vis4} vertices={} events={}",
        app.search.text,
        app.filtered_tracks().len(),
        s4.vertex_count,
        app.events_dispatched
    );
}

#[cfg(feature = "link-zgraphics")]
fn main() {
    use aur_ui::window::ZgWindowRunner;

    let mut args = std::env::args().skip(1);
    let vert_path = args
        .next()
        .expect("usage: auralis_window <ui_sdf.vert.spv> <ui_sdf.frag.spv>");
    let frag_path = args
        .next()
        .expect("usage: auralis_window <ui_sdf.vert.spv> <ui_sdf.frag.spv>");
    let vert_spv = std::fs::read(&vert_path).expect("failed to read vertex SPIR-V");
    let frag_spv = std::fs::read(&frag_path).expect("failed to read fragment SPIR-V");

    let cfg = WindowConfig {
        title: "Auralis v2".into(),
        ..WindowConfig::default()
    };
    let mut runner =
        ZgWindowRunner::open(cfg, &vert_spv, &frag_spv).expect("failed to open window");
    let mut app = AuralisShellApp::new();
    let mut atlas = FontAtlas::new(512, 512);

    let mut measurer = aur_ui::runtime::CachedTextMeasurer::new();
    runner
        .run(&mut atlas, |frame, events, _dpi| {
            let _ = app.step_frame(frame, &mut measurer, events);
        })
        .expect("window run loop failed");
}
