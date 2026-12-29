//! Tauri-free playback service.
//!
//! Wraps [`AudioPlayer`] with track repository lookup, `sync://` remote track
//! materialization, library queue seeding and now-playing snapshots.

use crate::domain::models::{AudioFormat, NowPlaying, RepeatMode, Track, TrackFilter};
use crate::domain::repositories::TrackRepository;
use crate::domain::services::SyncService;
use crate::infrastructure::media::AudioPlayer;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tracing::{info, warn};
use uuid::Uuid;

/// Playback queue snapshot.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PlaybackQueue {
    pub tracks: Vec<Track>,
    pub current_index: Option<usize>,
}

/// Seek request payload.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SeekRequest {
    pub position_secs: u32,
}

/// Progress snapshot emitted to the UI.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlaybackProgress {
    pub position: f64,
    pub duration: f64,
}

/// Select the queue index for `current_id`, falling back to the first track.
pub fn select_queue_index(tracks: &[Track], current_id: Option<Uuid>) -> Option<usize> {
    current_id
        .and_then(|cid| tracks.iter().position(|t| t.id == cid))
        .or(Some(0))
}

/// Return `true` when the queue must be reseeded so it contains `track_id`.
pub fn needs_queue_seed(queue: &[Track], track_id: Uuid) -> bool {
    queue.is_empty() || !queue.iter().any(|t| t.id == track_id)
}

/// Build a [`NowPlaying`] snapshot from a track and current player state.
pub fn build_now_playing(
    track: Track,
    position_secs: u32,
    is_playing: bool,
    volume: f32,
    repeat_mode: RepeatMode,
    shuffle_enabled: bool,
) -> NowPlaying {
    NowPlaying {
        track,
        position_secs,
        is_playing,
        volume,
        repeat_mode,
        shuffle_enabled,
    }
}

/// Playback facade over [`AudioPlayer`].
#[derive(Clone)]
pub struct PlaybackService {
    player: Arc<AudioPlayer>,
    track_repo: Option<Arc<dyn TrackRepository>>,
    sync_service: Option<Arc<SyncService>>,
    app_data_dir: Option<PathBuf>,
}

impl PlaybackService {
    /// Create a playback service around an existing player.
    pub fn new(player: Arc<AudioPlayer>) -> Self {
        Self {
            player,
            track_repo: None,
            sync_service: None,
            app_data_dir: None,
        }
    }

    /// Attach a track repository for ID lookups and library queue seeding.
    pub fn with_track_repo(mut self, track_repo: Arc<dyn TrackRepository>) -> Self {
        self.track_repo = Some(track_repo);
        self
    }

    /// Attach a sync service for on-demand `sync://` track fetching.
    pub fn with_sync_service(mut self, sync_service: Arc<SyncService>) -> Self {
        self.sync_service = Some(sync_service);
        self
    }

    /// Set the app data directory (used to cache remote sync audio).
    pub fn with_app_data_dir(mut self, app_data_dir: PathBuf) -> Self {
        self.app_data_dir = Some(app_data_dir);
        self
    }

    /// Access the underlying player.
    pub fn player(&self) -> &Arc<AudioPlayer> {
        &self.player
    }

    fn repo(&self) -> Result<&Arc<dyn TrackRepository>, String> {
        self.track_repo
            .as_ref()
            .ok_or_else(|| "Track repository is not configured for playback".to_string())
    }

    async fn lookup_track(&self, track_id: Uuid) -> Result<Track, String> {
        let repo = self.repo()?;
        let track = repo
            .find_by_id(track_id)
            .await
            .map_err(|e| format!("Failed to look up track: {e}"))?
            .ok_or_else(|| format!("Track not found: {track_id}"))?;
        Ok(track)
    }

    async fn materialize_remote_track(&self, track: &mut Track) -> Result<(), String> {
        if !track.file_path.starts_with("sync://") {
            return Ok(());
        }
        let sync_service = self
            .sync_service
            .as_ref()
            .ok_or_else(|| "Sync service is not configured for remote playback".to_string())?;
        let app_data_dir = self.app_data_dir.clone().ok_or_else(|| {
            "App data directory is not configured for remote playback".to_string()
        })?;
        let dest_dir = app_data_dir.join("music");
        tokio::fs::create_dir_all(&dest_dir)
            .await
            .map_err(|e| format!("Failed to create music directory: {e}"))?;
        let local_path = sync_service
            .fetch_audio_for_track(&track.id.to_string(), &dest_dir)
            .await
            .map_err(|e| {
                format!(
                    "Cannot play remote track: paired device is offline or audio not found ({e})"
                )
            })?;
        track.file_path = local_path.to_string_lossy().to_string();
        Ok(())
    }

    async fn now_playing_for(&self, track: Track, position_secs: u32) -> NowPlaying {
        build_now_playing(
            track,
            position_secs,
            self.player.is_playing().await,
            self.player.get_volume().await,
            self.player.get_repeat_mode().await,
            self.player.get_shuffle().await,
        )
    }

    /// Play a library track, optionally setting its queue index.
    pub async fn play(
        &self,
        track_id: Uuid,
        queue_index: Option<usize>,
    ) -> Result<NowPlaying, String> {
        info!(%track_id, ?queue_index, "Play command received");
        let mut track = self.lookup_track(track_id).await?;
        self.materialize_remote_track(&mut track).await?;

        let previous_index = self.player.get_current_index().await;
        if let Some(idx) = queue_index {
            self.player.set_current_index(Some(idx)).await;
        }

        let initial_dur = track.duration_secs;
        if let Err(e) = self.player.play_track(track.clone()).await {
            self.player.set_current_index(previous_index).await;
            warn!(
                %track_id,
                file_path = %track.file_path,
                title = %track.title,
                error = %e,
                "Playback failed"
            );
            return Err(format!(
                "Playback error [{} — {}]: {}",
                track.title, track.file_path, e
            ));
        }

        let track = self.player.get_current_track().await.unwrap_or(track);
        if track.duration_secs != initial_dur {
            if let Some(repo) = &self.track_repo {
                if let Err(e) = repo.update(&track).await {
                    warn!(id = %track.id, error = %e, "Failed to persist repaired duration");
                }
            }
        }

        let current_q = self.player.get_queue().await;
        if needs_queue_seed(&current_q, track_id) {
            let lib_tracks = match &self.track_repo {
                Some(repo) => repo
                    .find_all(TrackFilter::default())
                    .await
                    .unwrap_or_default(),
                None => Vec::new(),
            };
            if !lib_tracks.is_empty() && lib_tracks.iter().any(|t| t.id == track_id) {
                let idx = lib_tracks.iter().position(|t| t.id == track_id);
                self.player.set_queue(lib_tracks).await;
                self.player.set_current_index(idx).await;
            } else {
                self.player.set_queue(vec![track.clone()]).await;
                self.player.set_current_index(Some(0)).await;
            }
        }

        Ok(self.now_playing_for(track, 0).await)
    }

    /// Play an arbitrary local file path, inserting it into the library when
    /// it is not already indexed.
    pub async fn play_or_stream_track(
        &self,
        file_path: String,
        title: String,
        artist: Option<String>,
        duration_secs: u32,
        album_art_path: Option<String>,
    ) -> Result<NowPlaying, String> {
        let repo = self.repo()?;
        let existing = repo.find_by_path(&file_path).await.ok().flatten();
        let track = match existing {
            Some(t) => t,
            None => {
                let ext = std::path::Path::new(&file_path)
                    .extension()
                    .and_then(|e| e.to_str())
                    .unwrap_or("m4a");
                let format = AudioFormat::from_extension(ext).unwrap_or(AudioFormat::M4a);
                let mut t = Track::new(title, file_path.clone(), duration_secs, format);
                t.artist = artist;
                t.album_art_path = album_art_path;
                if let Err(e) = repo.insert(&t).await {
                    warn!(error = %e, "Could not insert stream track into DB (proceeding anyway)");
                }
                t
            }
        };

        if let Err(e) = self.player.play_track(track.clone()).await {
            warn!(
                file_path = %track.file_path,
                title = %track.title,
                error = %e,
                "play_or_stream_track failed"
            );
            return Err(format!(
                "Playback error [{} — {}]: {}",
                track.title, track.file_path, e
            ));
        }

        if self.player.get_queue().await.is_empty() {
            self.player.set_queue(vec![track.clone()]).await;
            self.player.set_current_index(Some(0)).await;
        }

        let initial_dur = track.duration_secs;
        let track = self.player.get_current_track().await.unwrap_or(track);
        if track.duration_secs != initial_dur {
            let _ = repo.update(&track).await;
        }

        Ok(self.now_playing_for(track, 0).await)
    }

    /// Pause the current track.
    pub async fn pause(&self) -> Result<(), String> {
        self.player
            .pause()
            .await
            .map_err(|e| format!("Pause error: {e}"))
    }

    /// Resume paused playback.
    pub async fn resume(&self) -> Result<(), String> {
        self.player
            .resume()
            .await
            .map_err(|e| format!("Resume error: {e}"))
    }

    /// Stop playback.
    pub async fn stop(&self) -> Result<(), String> {
        self.player
            .stop()
            .await
            .map_err(|e| format!("Stop error: {e}"))
    }

    /// Skip to the next queue entry.
    pub async fn next_track(&self) -> Result<Option<NowPlaying>, String> {
        let next = self
            .player
            .next()
            .await
            .map_err(|e| format!("Next track error: {e}"))?;
        match next {
            Some(track) => Ok(Some(self.now_playing_for(track, 0).await)),
            None => Ok(None),
        }
    }

    /// Return to the previous queue entry.
    pub async fn previous_track(&self) -> Result<Option<NowPlaying>, String> {
        let prev = self
            .player
            .previous()
            .await
            .map_err(|e| format!("Previous track error: {e}"))?;
        match prev {
            Some(track) => Ok(Some(self.now_playing_for(track, 0).await)),
            None => Ok(None),
        }
    }

    /// Seek within the current track.
    pub async fn seek(&self, request: SeekRequest) -> Result<(), String> {
        let position = Duration::from_secs(request.position_secs as u64);
        self.player
            .seek(position)
            .await
            .map_err(|e| format!("Seek error: {e}"))
    }

    /// Set output volume (0.0..=1.0).
    pub async fn set_volume(&self, volume: f32) -> Result<(), String> {
        if !(0.0..=1.0).contains(&volume) {
            return Err("Volume must be between 0.0 and 1.0".to_string());
        }
        self.player
            .set_volume(volume)
            .await
            .map_err(|e| format!("Set volume error: {e}"))
    }

    /// Set repeat mode.
    pub async fn set_repeat_mode(&self, mode: RepeatMode) {
        self.player.set_repeat_mode(mode).await;
    }

    /// Enable or disable shuffle.
    pub async fn set_shuffle(&self, enabled: bool) {
        self.player.set_shuffle(enabled).await;
    }

    /// Reset the hardware output stream (output route changed).
    pub fn reset_audio_sink(&self) {
        self.player.reset_output_stream();
    }

    /// Current now-playing snapshot, if a track is loaded.
    pub async fn get_now_playing(&self) -> Option<NowPlaying> {
        let track = self.player.get_current_track().await?;
        let position_secs = self.player.current_position().await.as_secs() as u32;
        Some(self.now_playing_for(track, position_secs).await)
    }

    /// Current queue snapshot.
    pub async fn get_queue(&self) -> PlaybackQueue {
        PlaybackQueue {
            tracks: self.player.get_queue().await,
            current_index: self.player.get_current_index().await,
        }
    }

    /// Append a library track to the queue.
    pub async fn add_to_queue(&self, track_id: Uuid) -> Result<PlaybackQueue, String> {
        let track = self.lookup_track(track_id).await?;
        self.player.add_to_queue(track).await;
        Ok(self.get_queue().await)
    }

    /// Insert a library track right after the current track.
    pub async fn play_next(&self, track_id: Uuid) -> Result<PlaybackQueue, String> {
        let track = self.lookup_track(track_id).await?;
        self.player.play_next(track).await;
        Ok(self.get_queue().await)
    }

    /// Remove the queue entry at `index`.
    pub async fn remove_from_queue(&self, index: usize) -> Result<PlaybackQueue, String> {
        self.player
            .remove_from_queue(index)
            .await
            .map_err(|e| format!("Remove from queue error: {e}"))?;
        Ok(self.get_queue().await)
    }

    /// Clear the queue.
    pub async fn clear_queue(&self) -> PlaybackQueue {
        self.player.clear_queue().await;
        self.get_queue().await
    }

    /// Replace the queue with `track_ids`, selecting `current_id` when found.
    pub async fn set_queue(
        &self,
        track_ids: Vec<Uuid>,
        current_id: Option<Uuid>,
    ) -> Result<PlaybackQueue, String> {
        let repo = self.repo()?;
        let tracks = repo
            .find_by_ids(&track_ids)
            .await
            .map_err(|e| format!("set_queue: failed to query tracks: {e}"))?;
        if tracks.is_empty() {
            return Err("set_queue: no valid tracks".to_string());
        }
        let index = select_queue_index(&tracks, current_id);
        self.player.set_queue(tracks.clone()).await;
        self.player.set_current_index(index).await;
        Ok(PlaybackQueue {
            tracks,
            current_index: index,
        })
    }

    /// Progress snapshot matching the watcher payload shape.
    pub async fn progress_snapshot(&self) -> PlaybackProgress {
        PlaybackProgress {
            position: self.player.current_position().await.as_secs_f64(),
            duration: self.player.duration().await.as_secs_f64(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn track(name: &str) -> Track {
        Track::new(
            name.to_string(),
            format!("/music/{name}.mp3"),
            120,
            AudioFormat::Mp3,
        )
    }

    #[test]
    fn queue_index_prefers_matching_track_and_falls_back_to_zero() {
        let tracks = vec![track("a"), track("b"), track("c")];
        assert_eq!(select_queue_index(&tracks, Some(tracks[1].id)), Some(1));
        assert_eq!(select_queue_index(&tracks, Some(Uuid::new_v4())), Some(0));
        assert_eq!(select_queue_index(&tracks, None), Some(0));
        assert_eq!(select_queue_index(&[], None), Some(0));
    }

    #[test]
    fn queue_seed_detection() {
        let tracks = vec![track("a"), track("b")];
        assert!(needs_queue_seed(&[], tracks[0].id));
        assert!(!needs_queue_seed(&tracks, tracks[0].id));
        assert!(needs_queue_seed(&tracks, Uuid::new_v4()));
    }

    #[test]
    fn now_playing_snapshot_preserves_all_fields() {
        let t = track("song");
        let id = t.id;
        let snapshot = build_now_playing(t, 12, true, 0.75, RepeatMode::One, true);
        assert_eq!(snapshot.track.id, id);
        assert_eq!(snapshot.position_secs, 12);
        assert!(snapshot.is_playing);
        assert_eq!(snapshot.volume, 0.75);
        assert!(matches!(snapshot.repeat_mode, RepeatMode::One));
        assert!(snapshot.shuffle_enabled);
    }

    #[test]
    fn seek_request_roundtrips() {
        let req = SeekRequest { position_secs: 42 };
        let json = serde_json::to_string(&req).unwrap();
        let back: SeekRequest = serde_json::from_str(&json).unwrap();
        assert_eq!(back.position_secs, 42);
    }
}
