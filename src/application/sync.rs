//! Tauri-free P2P sync service.
//!
//! Wraps [`SyncService`] with database-backed repository construction and
//! app-data path handling for remote audio/artwork fetches.

use crate::domain::models::{PairedDevice, PairingInfo, SyncStatus};
use crate::domain::repositories::{SettingsRepository, SyncRepository};
use crate::domain::services::SyncService;
use crate::infrastructure::database::repositories::{
    SqliteSettingsRepository, SqliteSyncRepository,
};
use crate::infrastructure::database::Database;
use crate::infrastructure::network::SyncEngine;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use uuid::Uuid;

/// Pairing completion request (PIN entered on the pairing device).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CompletePairingRequest {
    pub pin: String,
    pub device_name: String,
}

/// Build a [`SyncService`] wired to database-backed repositories.
pub fn build_sync_service(db: &Database, sync_engine: SyncEngine) -> SyncService {
    let db = Arc::new(db.clone());
    let settings_repository: Arc<dyn SettingsRepository> =
        Arc::new(SqliteSettingsRepository::new(db.clone()));
    let sync_repository: Arc<dyn SyncRepository> = Arc::new(SqliteSyncRepository::new(db));
    SyncService::new(settings_repository, sync_repository, Arc::new(sync_engine))
}

/// Application-level sync facade.
#[derive(Clone)]
pub struct SyncAppService {
    service: Arc<SyncService>,
    app_data_dir: PathBuf,
}

impl SyncAppService {
    /// Wrap an existing `SyncService` (already initialized or not).
    pub fn new(service: Arc<SyncService>, app_data_dir: PathBuf) -> Self {
        Self {
            service,
            app_data_dir,
        }
    }

    /// Construct and initialize a sync service from a database and engine.
    pub async fn initialize(
        db: &Database,
        sync_engine: SyncEngine,
        app_data_dir: PathBuf,
    ) -> Result<Self, String> {
        let service = build_sync_service(db, sync_engine);
        service
            .init()
            .await
            .map_err(|e| format!("Failed to initialize sync service: {e}"))?;
        Ok(Self::new(Arc::new(service), app_data_dir))
    }

    /// Access the underlying `SyncService`.
    pub fn service(&self) -> &Arc<SyncService> {
        &self.service
    }

    /// Directory where remote tracks are cached (`<app_data_dir>/music`).
    pub fn music_dir(&self) -> PathBuf {
        self.app_data_dir.join("music")
    }

    /// Directory used to cache remote artwork.
    pub fn artwork_dir(&self) -> PathBuf {
        crate::infrastructure::filesystem::MetadataExtractor::artwork_cache_dir()
    }

    /// List paired devices.
    pub async fn get_paired_devices(&self) -> Vec<PairedDevice> {
        self.service.get_paired_devices().await
    }

    /// Start a pairing request (PIN + QR ticket).
    pub async fn start_pairing(&self) -> Result<PairingInfo, String> {
        self.service
            .start_pairing()
            .await
            .map_err(|e| format!("Failed to start pairing: {e}"))
    }

    /// Complete pairing with a PIN.
    pub async fn complete_pairing(
        &self,
        request: CompletePairingRequest,
    ) -> Result<PairedDevice, String> {
        self.service
            .complete_pairing(request.pin, request.device_name)
            .await
            .map_err(|e| format!("Failed to complete pairing: {e}"))
    }

    /// Unpair (remove) a device.
    pub async fn unpair_device(&self, id: Uuid) -> Result<(), String> {
        self.service
            .unpair_device(id)
            .await
            .map_err(|e| format!("Failed to unpair device: {e}"))
    }

    /// Trigger a sync with `id` and return the refreshed status.
    pub async fn sync_with_device(&self, id: Uuid) -> Result<SyncStatus, String> {
        self.service
            .sync_with_device(id)
            .await
            .map_err(|e| format!("Failed to sync with device: {e}"))?;
        Ok(self.service.get_sync_status().await)
    }

    /// Get the current sync status snapshot.
    pub async fn get_sync_status(&self) -> SyncStatus {
        self.service.get_sync_status().await
    }

    /// Connect directly to a peer via address or ticket.
    pub async fn connect_peer_address(&self, address: &str) -> Result<String, String> {
        self.service
            .connect_address(address)
            .await
            .map_err(|e| format!("Failed to connect: {e}"))
    }

    /// Fetch a remote track's physical audio into sandboxed storage.
    pub async fn download_synced_track(&self, track_id: &str) -> Result<String, String> {
        let dest_dir = self.music_dir();
        tokio::fs::create_dir_all(&dest_dir)
            .await
            .map_err(|e| format!("Failed to create music directory: {e}"))?;
        let path = self
            .service
            .fetch_audio_for_track(track_id, &dest_dir)
            .await
            .map_err(|e| format!("Failed to fetch track audio: {e}"))?;
        Ok(path.to_string_lossy().to_string())
    }

    /// Fetch a remote track's artwork into the artwork cache.
    pub async fn download_synced_artwork(&self, track_id: &str) -> Result<PathBuf, String> {
        let dest_dir = self.artwork_dir();
        tokio::fs::create_dir_all(&dest_dir)
            .await
            .map_err(|e| format!("Failed to create artwork cache: {e}"))?;
        self.service
            .fetch_artwork_for_track(track_id, &dest_dir)
            .await
            .map_err(|e| format!("Failed to fetch remote artwork: {e}"))
    }

    /// Resolve a local audio cache path for `track_id` (compat helper).
    pub fn audio_destination(&self) -> &Path {
        Path::new(&self.app_data_dir)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_db() -> (Database, PathBuf) {
        let path = std::env::temp_dir().join(format!("auralis_app_sync_{}.db", Uuid::new_v4()));
        let db = Database::new(&path).expect("db");
        db.run_migrations().expect("migrations");
        (db, path)
    }

    #[test]
    fn pairing_request_serializes() {
        let req = CompletePairingRequest {
            pin: "123456".into(),
            device_name: "Phone".into(),
        };
        let json = serde_json::to_string(&req).unwrap();
        let back: CompletePairingRequest = serde_json::from_str(&json).unwrap();
        assert_eq!(back.pin, "123456");
        assert_eq!(back.device_name, "Phone");
    }

    #[tokio::test]
    async fn initialize_loads_repositories_and_empty_state() {
        let (db, db_path) = temp_db();
        let service = SyncAppService::initialize(
            &db,
            SyncEngine::new(),
            PathBuf::from("/tmp/auralis-sync-test"),
        )
        .await
        .expect("sync service");
        assert!(service.get_paired_devices().await.is_empty());
        let status = service.get_sync_status().await;
        assert!(status.enabled);
        assert_eq!(status.connected_devices, 0);
        assert!(service.music_dir().ends_with("music"));
        // Unpairing an unknown id is a safe no-op.
        service.unpair_device(Uuid::new_v4()).await.unwrap();
        let _ = std::fs::remove_file(&db_path);
    }
}
