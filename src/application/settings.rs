//! Tauri-free settings service.
//!
//! Wraps the SQLite settings repository and shared validation rules used by
//! both the native shell and the legacy command layer.

use crate::domain::models::Settings;
use crate::domain::repositories::SettingsRepository;
use crate::infrastructure::database::repositories::SqliteSettingsRepository;
use crate::infrastructure::database::Database;
use std::sync::Arc;

/// Application version compiled into the crate.
pub fn app_version() -> &'static str {
    env!("CARGO_PKG_VERSION")
}

/// Validate the mutable fields of [`Settings`].
pub fn validate_settings(settings: &Settings) -> Result<(), String> {
    if !(0.0..=1.0).contains(&settings.audio.volume) {
        return Err("Volume must be between 0.0 and 1.0".to_string());
    }
    if !(64..=320).contains(&settings.downloads.default_quality) {
        return Err("Audio quality must be between 64 and 320 kbps".to_string());
    }
    if settings.downloads.max_concurrent == 0 || settings.downloads.max_concurrent > 10 {
        return Err("Max concurrent downloads must be between 1 and 10".to_string());
    }
    if settings.language.len() != 2 && settings.language.len() != 5 {
        return Err("Language code must be 2 (en) or 5 (en-US) characters".to_string());
    }
    Ok(())
}

/// Settings facade over a [`SettingsRepository`].
#[derive(Clone)]
pub struct SettingsService {
    repository: Arc<dyn SettingsRepository>,
}

impl SettingsService {
    /// Create a service around an existing repository.
    pub fn new(repository: Arc<dyn SettingsRepository>) -> Self {
        Self { repository }
    }

    /// Build a service backed by the SQLite settings table.
    pub fn from_database(db: &Database) -> Self {
        Self::new(Arc::new(SqliteSettingsRepository::new(Arc::new(
            db.clone(),
        ))))
    }

    /// Access the underlying repository.
    pub fn repository(&self) -> &Arc<dyn SettingsRepository> {
        &self.repository
    }

    /// Load current settings.
    pub async fn get_settings(&self) -> Result<Settings, String> {
        self.repository
            .get_settings()
            .await
            .map_err(|e| format!("Failed to fetch settings: {e}"))
    }

    /// Validate and persist settings, returning the stored value.
    pub async fn update_settings(&self, settings: Settings) -> Result<Settings, String> {
        validate_settings(&settings)?;
        self.repository
            .save_settings(&settings)
            .await
            .map_err(|e| format!("Failed to save settings: {e}"))?;
        Ok(settings)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use uuid::Uuid;

    fn temp_db() -> (Database, std::path::PathBuf) {
        let path = std::env::temp_dir().join(format!("auralis_app_settings_{}.db", Uuid::new_v4()));
        let db = Database::new(&path).expect("db");
        db.run_migrations().expect("migrations");
        (db, path)
    }

    #[test]
    fn validation_accepts_defaults_and_rejects_out_of_range() {
        let mut settings = Settings::default();
        assert!(validate_settings(&settings).is_ok());

        settings.audio.volume = 1.5;
        assert!(validate_settings(&settings).unwrap_err().contains("Volume"));
        settings.audio.volume = 0.5;

        settings.downloads.default_quality = 32;
        assert!(validate_settings(&settings)
            .unwrap_err()
            .contains("quality"));
        settings.downloads.default_quality = 192;

        settings.downloads.max_concurrent = 0;
        assert!(validate_settings(&settings)
            .unwrap_err()
            .contains("Max concurrent"));
        settings.downloads.max_concurrent = 11;
        assert!(validate_settings(&settings)
            .unwrap_err()
            .contains("Max concurrent"));
        settings.downloads.max_concurrent = 4;

        settings.language = "english".to_string();
        assert!(validate_settings(&settings)
            .unwrap_err()
            .contains("Language"));
        settings.language = "en-US".to_string();
        assert!(validate_settings(&settings).is_ok());
        settings.language = "en".to_string();
        assert!(validate_settings(&settings).is_ok());
    }

    #[tokio::test]
    async fn save_and_get_roundtrip() {
        let (db, db_path) = temp_db();
        let service = SettingsService::from_database(&db);
        let mut settings = service.get_settings().await.unwrap();
        assert!(!app_version().is_empty());

        settings.audio.volume = 0.42;
        settings.language = "hi".to_string();
        let saved = service.update_settings(settings.clone()).await.unwrap();
        assert_eq!(saved.audio.volume, 0.42);

        let loaded = service.get_settings().await.unwrap();
        assert_eq!(loaded.audio.volume, 0.42);
        assert_eq!(loaded.language, "hi");

        let mut invalid = loaded;
        invalid.downloads.max_concurrent = 0;
        assert!(service.update_settings(invalid).await.is_err());

        let _ = std::fs::remove_file(&db_path);
    }
}
