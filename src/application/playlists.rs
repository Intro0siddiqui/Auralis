//! Tauri-free playlist management service.
//!
//! Mirrors the playlist command surface (CRUD, track membership, ordering,
//! built-in smart playlists) without any UI runtime dependency.

use crate::domain::models::{
    Playlist, SmartPlaylistCriteria, SmartSortField, Track, TrackFilter, TrackSortField,
};
use crate::domain::repositories::{PlaylistRepository, TrackRepository};
use crate::infrastructure::database::repositories::{
    SqlitePlaylistRepository, SqliteTrackRepository,
};
use crate::infrastructure::database::Database;
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use uuid::Uuid;

/// Playlist creation request.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CreatePlaylistRequest {
    pub name: String,
    pub description: Option<String>,
    pub track_ids: Option<Vec<Uuid>>,
}

/// Playlist metadata update request.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UpdatePlaylistRequest {
    pub name: Option<String>,
    pub description: Option<String>,
}

/// Reorder request carrying the full desired track id order.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReorderRequest {
    pub track_ids: Vec<Uuid>,
}

/// Built-in smart playlist identifiers (string form).
pub const SMART_FAVORITES_ID: &str = "smart_favorites";
pub const SMART_RECENT_ID: &str = "smart_recent";
pub const SMART_MOST_PLAYED_ID: &str = "smart_most_played";

/// Built-in smart playlist UUIDs.
pub const SMART_FAVORITES_UUID: Uuid = Uuid::from_u128(1);
pub const SMART_RECENT_UUID: Uuid = Uuid::from_u128(2);
pub const SMART_MOST_PLAYED_UUID: Uuid = Uuid::from_u128(3);

/// List of the reserved built-in smart playlist UUIDs.
pub fn is_reserved_smart_uuid(id: Uuid) -> bool {
    id == SMART_FAVORITES_UUID || id == SMART_RECENT_UUID || id == SMART_MOST_PLAYED_UUID
}

/// Test whether a track matches the range/count constraints of `criteria`.
pub fn matches_smart_criteria(track: &Track, criteria: &SmartPlaylistCriteria) -> bool {
    let year_ok = match (criteria.year_from, criteria.year_to, track.year) {
        (Some(from), Some(to), Some(y)) => y >= from && y <= to,
        (Some(from), None, Some(y)) => y >= from,
        (None, Some(to), Some(y)) => y <= to,
        _ => true,
    };
    let play_ok = match (criteria.min_play_count, criteria.max_play_count) {
        (Some(min), Some(max)) => track.play_count >= min && track.play_count <= max,
        (Some(min), None) => track.play_count >= min,
        (None, Some(max)) => track.play_count <= max,
        _ => true,
    };
    year_ok && play_ok
}

/// Convert smart-playlist criteria into a repository track filter.
pub fn track_filter_for_criteria(criteria: &SmartPlaylistCriteria) -> TrackFilter {
    TrackFilter {
        artist: criteria.artist.clone(),
        album: criteria.album.clone(),
        genre: criteria.genre.clone(),
        downloaded_only: criteria.downloaded_only,
        limit: Some(criteria.limit.max(1)),
        sort_desc: criteria.sort_desc,
        sort_by: match criteria.sort_by {
            SmartSortField::Title => Some(TrackSortField::Title),
            SmartSortField::Artist => Some(TrackSortField::Artist),
            SmartSortField::Album => Some(TrackSortField::Album),
            SmartSortField::DateAdded => Some(TrackSortField::DateAdded),
            SmartSortField::LastPlayed => Some(TrackSortField::LastPlayed),
            SmartSortField::PlayCount => Some(TrackSortField::PlayCount),
            SmartSortField::Year => Some(TrackSortField::Year),
            SmartSortField::Random => None,
        },
        ..Default::default()
    }
}

/// Playlist facade over playlist and track repositories.
#[derive(Clone)]
pub struct PlaylistService {
    playlist_repo: Arc<dyn PlaylistRepository>,
    track_repo: Arc<dyn TrackRepository>,
}

impl PlaylistService {
    /// Create a service from already-constructed repositories.
    pub fn new(
        playlist_repo: Arc<dyn PlaylistRepository>,
        track_repo: Arc<dyn TrackRepository>,
    ) -> Self {
        Self {
            playlist_repo,
            track_repo,
        }
    }

    /// Build repositories directly from a database handle.
    pub fn from_database(db: &Database) -> Self {
        let db = Arc::new(db.clone());
        Self::new(
            Arc::new(SqlitePlaylistRepository::new(db.clone())),
            Arc::new(SqliteTrackRepository::new(db)),
        )
    }

    /// Access the playlist repository.
    pub fn playlist_repo(&self) -> &Arc<dyn PlaylistRepository> {
        &self.playlist_repo
    }

    /// Access the track repository.
    pub fn track_repo(&self) -> &Arc<dyn TrackRepository> {
        &self.track_repo
    }

    /// Build the three built-in virtual smart playlists populated with tracks.
    pub async fn build_smart_playlists(&self) -> Vec<Playlist> {
        let mut smart = Vec::with_capacity(3);

        let fav_filter = TrackFilter {
            is_favorite: Some(true),
            sort_by: Some(TrackSortField::DateAdded),
            sort_desc: true,
            ..Default::default()
        };
        let fav_tracks = self
            .track_repo
            .find_all(fav_filter)
            .await
            .unwrap_or_default();
        let mut favorites = Playlist::new("Favorites".to_string());
        favorites.id = SMART_FAVORITES_UUID;
        favorites.description = Some("Your favorite liked tracks".to_string());
        favorites.is_smart = true;
        favorites.track_ids = fav_tracks.into_iter().map(|t| t.id).collect();
        smart.push(favorites);

        let recent_tracks = self.track_repo.recent(100).await.unwrap_or_default();
        let mut recent = Playlist::new("Recently Added".to_string());
        recent.id = SMART_RECENT_UUID;
        recent.description = Some("Recently added tracks in your library".to_string());
        recent.is_smart = true;
        recent.smart_criteria = Some(SmartPlaylistCriteria {
            sort_by: SmartSortField::DateAdded,
            sort_desc: true,
            limit: 100,
            ..Default::default()
        });
        recent.track_ids = recent_tracks.into_iter().map(|t| t.id).collect();
        smart.push(recent);

        let most_played_tracks = self.track_repo.most_played(100).await.unwrap_or_default();
        let mut most_played = Playlist::new("Most Played".to_string());
        most_played.id = SMART_MOST_PLAYED_UUID;
        most_played.description = Some("Your most frequently played tracks".to_string());
        most_played.is_smart = true;
        most_played.smart_criteria = Some(SmartPlaylistCriteria {
            sort_by: SmartSortField::PlayCount,
            sort_desc: true,
            limit: 100,
            ..Default::default()
        });
        most_played.track_ids = most_played_tracks.into_iter().map(|t| t.id).collect();
        smart.push(most_played);

        smart
    }

    /// Resolve tracks for `track_ids` preserving input order.
    pub async fn tracks_for_playlist(&self, track_ids: &[Uuid]) -> Vec<Track> {
        if track_ids.is_empty() {
            return Vec::new();
        }
        self.track_repo
            .find_by_ids(track_ids)
            .await
            .unwrap_or_default()
    }

    /// Get all playlists including built-in smart playlists.
    pub async fn get_playlists(&self) -> Result<Vec<Playlist>, String> {
        let user_playlists = self
            .playlist_repo
            .find_all()
            .await
            .map_err(|e| format!("Failed to fetch playlists: {e}"))?;

        let mut all = self.build_smart_playlists().await;
        for pl in user_playlists {
            if !is_reserved_smart_uuid(pl.id) {
                all.push(pl);
            }
        }
        Ok(all)
    }

    /// Get one playlist (smart or user) along with its resolved tracks.
    pub async fn get_playlist(&self, id: &str) -> Result<Option<(Playlist, Vec<Track>)>, String> {
        if id == SMART_FAVORITES_ID || id == SMART_FAVORITES_UUID.to_string() {
            let tracks = self
                .track_repo
                .find_all(TrackFilter {
                    is_favorite: Some(true),
                    sort_by: Some(TrackSortField::DateAdded),
                    sort_desc: true,
                    ..Default::default()
                })
                .await
                .map_err(|e| format!("Failed to fetch favorites tracks: {e}"))?;
            let mut playlist = Playlist::new("Favorites".to_string());
            playlist.id = SMART_FAVORITES_UUID;
            playlist.description = Some("Your favorite liked tracks".to_string());
            playlist.is_smart = true;
            playlist.track_ids = tracks.iter().map(|t| t.id).collect();
            return Ok(Some((playlist, tracks)));
        }

        if id == SMART_RECENT_ID || id == SMART_RECENT_UUID.to_string() {
            let tracks = self
                .track_repo
                .recent(100)
                .await
                .map_err(|e| format!("Failed to fetch recent tracks: {e}"))?;
            let mut playlist = Playlist::new("Recently Added".to_string());
            playlist.id = SMART_RECENT_UUID;
            playlist.description = Some("Recently added tracks in your library".to_string());
            playlist.is_smart = true;
            playlist.smart_criteria = Some(SmartPlaylistCriteria {
                sort_by: SmartSortField::DateAdded,
                sort_desc: true,
                limit: 100,
                ..Default::default()
            });
            playlist.track_ids = tracks.iter().map(|t| t.id).collect();
            return Ok(Some((playlist, tracks)));
        }

        if id == SMART_MOST_PLAYED_ID || id == SMART_MOST_PLAYED_UUID.to_string() {
            let tracks = self
                .track_repo
                .most_played(100)
                .await
                .map_err(|e| format!("Failed to fetch most played tracks: {e}"))?;
            let mut playlist = Playlist::new("Most Played".to_string());
            playlist.id = SMART_MOST_PLAYED_UUID;
            playlist.description = Some("Your most frequently played tracks".to_string());
            playlist.is_smart = true;
            playlist.smart_criteria = Some(SmartPlaylistCriteria {
                sort_by: SmartSortField::PlayCount,
                sort_desc: true,
                limit: 100,
                ..Default::default()
            });
            playlist.track_ids = tracks.iter().map(|t| t.id).collect();
            return Ok(Some((playlist, tracks)));
        }

        let parsed_id = match Uuid::parse_str(id) {
            Ok(u) => u,
            Err(_) => return Ok(None),
        };
        let playlist = self
            .playlist_repo
            .find_by_id(parsed_id)
            .await
            .map_err(|e| format!("Failed to fetch playlist: {e}"))?;

        match playlist {
            Some(playlist) => {
                let tracks = self.tracks_for_playlist(&playlist.track_ids).await;
                Ok(Some((playlist, tracks)))
            }
            None => Ok(None),
        }
    }

    /// Create a new playlist.
    pub async fn create_playlist(
        &self,
        request: CreatePlaylistRequest,
    ) -> Result<Playlist, String> {
        let mut playlist = Playlist::new(request.name);
        playlist.description = request.description;
        if let Some(track_ids) = request.track_ids {
            playlist.add_tracks(track_ids);
        }
        self.playlist_repo
            .insert(&playlist)
            .await
            .map_err(|e| format!("Failed to create playlist: {e}"))?;
        Ok(playlist)
    }

    /// Update playlist name/description.
    pub async fn update_playlist(
        &self,
        id: Uuid,
        request: UpdatePlaylistRequest,
    ) -> Result<Playlist, String> {
        let mut playlist = self
            .playlist_repo
            .find_by_id(id)
            .await
            .map_err(|e| format!("Failed to fetch playlist: {e}"))?
            .ok_or_else(|| format!("Playlist not found: {id}"))?;

        if let Some(name) = request.name {
            playlist.name = name;
        }
        if let Some(description) = request.description {
            playlist.description = Some(description);
        }
        playlist.updated_at = chrono::Utc::now();

        self.playlist_repo
            .update(&playlist)
            .await
            .map_err(|e| format!("Failed to update playlist: {e}"))?;
        Ok(playlist)
    }

    /// Delete a playlist.
    pub async fn delete_playlist(&self, id: Uuid) -> Result<(), String> {
        self.playlist_repo
            .delete(id)
            .await
            .map_err(|e| format!("Failed to delete playlist: {e}"))
    }

    /// Append tracks to a playlist.
    pub async fn add_tracks_to_playlist(
        &self,
        playlist_id: Uuid,
        track_ids: Vec<Uuid>,
    ) -> Result<Playlist, String> {
        let mut playlist = self
            .playlist_repo
            .find_by_id(playlist_id)
            .await
            .map_err(|e| format!("Failed to fetch playlist: {e}"))?
            .ok_or_else(|| format!("Playlist not found: {playlist_id}"))?;
        playlist.add_tracks(track_ids);
        self.playlist_repo
            .update(&playlist)
            .await
            .map_err(|e| format!("Failed to add tracks to playlist: {e}"))?;
        Ok(playlist)
    }

    /// Remove tracks from a playlist.
    pub async fn remove_tracks_from_playlist(
        &self,
        playlist_id: Uuid,
        track_ids: Vec<Uuid>,
    ) -> Result<Playlist, String> {
        let mut playlist = self
            .playlist_repo
            .find_by_id(playlist_id)
            .await
            .map_err(|e| format!("Failed to fetch playlist: {e}"))?
            .ok_or_else(|| format!("Playlist not found: {playlist_id}"))?;
        for id in track_ids {
            playlist.remove_track(id);
        }
        self.playlist_repo
            .update(&playlist)
            .await
            .map_err(|e| format!("Failed to remove tracks from playlist: {e}"))?;
        Ok(playlist)
    }

    /// Reorder tracks within a playlist.
    pub async fn reorder_playlist_tracks(
        &self,
        playlist_id: Uuid,
        request: ReorderRequest,
    ) -> Result<Playlist, String> {
        let mut playlist = self
            .playlist_repo
            .find_by_id(playlist_id)
            .await
            .map_err(|e| format!("Failed to fetch playlist: {e}"))?
            .ok_or_else(|| format!("Playlist not found: {playlist_id}"))?;
        playlist.reorder(request.track_ids);
        self.playlist_repo
            .update(&playlist)
            .await
            .map_err(|e| format!("Failed to reorder playlist tracks: {e}"))?;
        Ok(playlist)
    }

    /// Create a criteria-backed smart playlist.
    pub async fn create_smart_playlist(
        &self,
        name: String,
        criteria: SmartPlaylistCriteria,
    ) -> Result<Playlist, String> {
        let filter = track_filter_for_criteria(&criteria);
        let mut tracks = self
            .track_repo
            .find_all(filter)
            .await
            .map_err(|e| format!("Failed to resolve smart playlist tracks: {e}"))?;

        tracks.retain(|t| matches_smart_criteria(t, &criteria));

        if matches!(criteria.sort_by, SmartSortField::Random) {
            use rand::prelude::*;
            tracks.shuffle(&mut rand::rng());
        }

        let track_ids: Vec<Uuid> = tracks
            .into_iter()
            .take(criteria.limit as usize)
            .map(|t| t.id)
            .collect();

        let mut playlist = Playlist::new(name);
        playlist.is_smart = true;
        playlist.smart_criteria = Some(criteria);
        playlist.add_tracks(track_ids);
        self.playlist_repo
            .insert(&playlist)
            .await
            .map_err(|e| format!("Failed to create smart playlist: {e}"))?;
        Ok(playlist)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::models::AudioFormat;

    fn temp_db() -> (Arc<Database>, std::path::PathBuf) {
        let path =
            std::env::temp_dir().join(format!("auralis_app_playlists_{}.db", Uuid::new_v4()));
        let db = Database::new(&path).expect("db");
        db.run_migrations().expect("migrations");
        (Arc::new(db), path)
    }

    #[test]
    fn smart_criteria_matches_year_and_play_count() {
        let mut track = Track::new(
            "T".to_string(),
            "/music/t.mp3".to_string(),
            120,
            AudioFormat::Mp3,
        );
        track.year = Some(2020);
        track.play_count = 10;

        let criteria = SmartPlaylistCriteria {
            year_from: Some(2015),
            year_to: Some(2022),
            min_play_count: Some(5),
            max_play_count: Some(20),
            ..Default::default()
        };
        assert!(matches_smart_criteria(&track, &criteria));

        let mut too_old = criteria.clone();
        too_old.year_from = Some(2021);
        assert!(!matches_smart_criteria(&track, &too_old));

        let mut too_popular = criteria.clone();
        too_popular.max_play_count = Some(9);
        assert!(!matches_smart_criteria(&track, &too_popular));

        let no_year = SmartPlaylistCriteria {
            year_from: Some(2021),
            ..Default::default()
        };
        track.year = None;
        assert!(matches_smart_criteria(&track, &no_year));
    }

    #[test]
    fn criteria_to_filter_maps_sort_fields_and_clamps_limit() {
        let criteria = SmartPlaylistCriteria {
            artist: Some("A".into()),
            album: Some("B".into()),
            genre: Some("C".into()),
            downloaded_only: true,
            sort_by: SmartSortField::PlayCount,
            sort_desc: true,
            limit: 0,
            ..Default::default()
        };
        let filter = track_filter_for_criteria(&criteria);
        assert_eq!(filter.artist.as_deref(), Some("A"));
        assert_eq!(filter.album.as_deref(), Some("B"));
        assert_eq!(filter.genre.as_deref(), Some("C"));
        assert!(filter.downloaded_only);
        assert_eq!(filter.limit, Some(1));
        assert!(filter.sort_desc);
        assert!(matches!(filter.sort_by, Some(TrackSortField::PlayCount)));

        let random = SmartPlaylistCriteria {
            sort_by: SmartSortField::Random,
            ..Default::default()
        };
        assert!(track_filter_for_criteria(&random).sort_by.is_none());
    }

    #[tokio::test]
    async fn playlists_crud_and_smart_views() {
        let (db, db_path) = temp_db();
        let service = PlaylistService::from_database(&db);
        let tracks = service.track_repo().clone();

        let mut fav = Track::new(
            "Fav".to_string(),
            "/music/fav.mp3".to_string(),
            100,
            AudioFormat::Mp3,
        );
        fav.is_favorite = true;
        fav.play_count = 30;
        tracks.insert(&fav).await.unwrap();
        let other = Track::new(
            "Other".to_string(),
            "/music/other.mp3".to_string(),
            100,
            AudioFormat::Mp3,
        );
        tracks.insert(&other).await.unwrap();

        let all = service.get_playlists().await.unwrap();
        assert_eq!(all.len(), 3);
        assert!(all.iter().any(|p| p.id == SMART_FAVORITES_UUID));
        let (fav_pl, fav_tracks) = service
            .get_playlist(SMART_FAVORITES_ID)
            .await
            .unwrap()
            .unwrap();
        assert!(fav_pl.is_smart);
        assert_eq!(fav_tracks.len(), 1);
        assert_eq!(fav_tracks[0].id, fav.id);

        let created = service
            .create_playlist(CreatePlaylistRequest {
                name: "Road".to_string(),
                description: Some("Trip".to_string()),
                track_ids: Some(vec![fav.id]),
            })
            .await
            .unwrap();
        assert_eq!(created.track_ids, vec![fav.id]);

        let updated = service
            .update_playlist(
                created.id,
                UpdatePlaylistRequest {
                    name: Some("Road 2".to_string()),
                    description: None,
                },
            )
            .await
            .unwrap();
        assert_eq!(updated.name, "Road 2");
        assert_eq!(updated.description.as_deref(), Some("Trip"));

        let added = service
            .add_tracks_to_playlist(created.id, vec![other.id])
            .await
            .unwrap();
        assert_eq!(added.track_ids.len(), 2);

        let reordered = service
            .reorder_playlist_tracks(
                created.id,
                ReorderRequest {
                    track_ids: vec![other.id, fav.id],
                },
            )
            .await
            .unwrap();
        assert_eq!(reordered.track_ids, vec![other.id, fav.id]);

        let removed = service
            .remove_tracks_from_playlist(created.id, vec![other.id])
            .await
            .unwrap();
        assert_eq!(removed.track_ids, vec![fav.id]);

        let (pl, resolved) = service
            .get_playlist(&created.id.to_string())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(pl.id, created.id);
        assert_eq!(resolved.len(), 1);
        assert_eq!(resolved[0].id, fav.id);

        service.delete_playlist(created.id).await.unwrap();
        assert!(service
            .get_playlist(&created.id.to_string())
            .await
            .unwrap()
            .is_none());

        let custom_smart = service
            .create_smart_playlist(
                "Popular".to_string(),
                SmartPlaylistCriteria {
                    min_play_count: Some(10),
                    limit: 10,
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert!(custom_smart.is_smart);
        assert_eq!(custom_smart.track_ids, vec![fav.id]);

        let _ = std::fs::remove_file(&db_path);
    }
}
