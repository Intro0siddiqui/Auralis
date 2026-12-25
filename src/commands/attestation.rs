//! Attestation & PO Token Harvester Commands
//!
//! Tauri command surface for the on-demand hidden OS WebView PO-token harvester
//! ([`crate::infrastructure::media::po_token_harvester::PoTokenHarvester`]).
//! Harvested tokens are persisted into Auralis's SQLite `youtube_po_tokens`
//! cache so steady-state memory remains zero-WebView.

use crate::infrastructure::media::po_token_cache::PoTokenCache;
pub use crate::infrastructure::media::po_token_harvester::{HarvestedPoToken, PoTokenHarvester};
use tauri::{AppHandle, Manager};
use tracing::info;

/// IPC handler called by the injected harvester hook inside the hidden WebView.
#[tauri::command]
pub async fn record_harvested_po_token(
    app: AppHandle,
    payload: HarvestedPoToken,
) -> Result<(), String> {
    info!(
        video_id = %payload.video_id,
        token_len = payload.po_token.len(),
        "Received harvested PO token from WebView hook"
    );

    let harvester = app
        .try_state::<PoTokenHarvester>()
        .ok_or_else(|| "PO-token harvester state is not initialized".to_string())?;

    let _ = harvester.submit_harvested(payload)?;
    Ok(())
}

/// Returns a valid cached PO token or spawns a temporary hidden WebView
/// (single-flight deduplicated, 18s timeout, unconditionally closed on exit)
/// to harvest a fresh token and persist it into SQLite.
#[tauri::command]
pub async fn harvest_po_token(
    app: AppHandle,
    video_id: String,
    client_name: Option<String>,
    force_refresh: Option<bool>,
) -> Result<HarvestedPoToken, String> {
    let client = client_name.unwrap_or_else(|| "WEB".to_string());
    let cache_key = PoTokenCache::build_cache_key(&client, "global");

    let harvester = app
        .try_state::<PoTokenHarvester>()
        .ok_or_else(|| "PO-token harvester state is not initialized".to_string())?;

    let cached = harvester
        .get_or_harvest(
            &app,
            &video_id,
            &client,
            &cache_key,
            force_refresh.unwrap_or(false),
        )
        .await?;

    Ok(HarvestedPoToken {
        video_id,
        po_token: cached.po_token,
        visitor_data: (!cached.visitor_data.is_empty()).then_some(cached.visitor_data),
        source: "sqlite_cache_or_webview_harvest".to_string(),
    })
}
