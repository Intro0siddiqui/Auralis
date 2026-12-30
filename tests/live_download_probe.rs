#![cfg(not(feature = "tauri-ui"))]

use auralis_lib::application::attestation::PoTokenService;
use auralis_lib::application::downloads::{DownloadRequest, DownloadService};
use auralis_lib::infrastructure::media::{Downloader, PoTokenCache};
use std::time::Duration;

#[tokio::test]
#[ignore]
async fn live_resolve_probe() {
    let url = std::env::var("PROBE_URL")
        .unwrap_or_else(|_| "https://www.youtube.com/watch?v=jNQXAC9IVRw".to_string());
    let opts = serde_json::json!({ "container": "auto" });
    let res =
        auralis_lib::application::resolver::resolve_youtube_track_without_po_tokens(&url, &opts)
            .await;
    match &res {
        Ok(t) => eprintln!(
            "RESOLVE OK: title={:?} ext={:?} client={:?} bytes={:?} duration={:?} url_host={:?}",
            t.title,
            t.ext,
            t.client,
            t.total_bytes,
            t.duration,
            t.stream_url.split('/').nth(2)
        ),
        Err(e) => eprintln!("RESOLVE ERR: {e}"),
    }
    assert!(res.is_ok(), "resolve failed");
}

#[tokio::test]
#[ignore]
async fn live_download_probe() {
    let url = std::env::var("PROBE_URL")
        .unwrap_or_else(|_| "https://www.youtube.com/watch?v=jNQXAC9IVRw".to_string());
    let tmp = std::env::temp_dir().join(format!("auralis_live_dl_{}", uuid::Uuid::new_v4()));
    let downloads_dir = tmp.join("downloads");
    std::fs::create_dir_all(&downloads_dir).unwrap();

    let downloader = Downloader::new(downloads_dir.clone());
    let service =
        DownloadService::new(downloader, downloads_dir.clone()).with_app_data_dir(tmp.clone());
    let cache = PoTokenCache::in_memory().expect("in-memory po cache");
    let po = PoTokenService::new(cache);

    let request = DownloadRequest {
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
    };

    let progress = service
        .start_download(request, Some(&po), &())
        .await
        .expect("start_download");
    eprintln!("QUEUED: id={} status={:?}", progress.id, progress.status);
    let outcome = service
        .wait_for_settled(progress.id, Duration::from_millis(250), |p| {
            eprintln!(
                "PROGRESS: status={:?} {:.0}% bytes={}/{:?} err={:?}",
                p.status,
                p.progress * 100.0,
                p.downloaded_bytes,
                p.total_bytes,
                p.error
            );
        })
        .await
        .expect("wait_for_settled");
    eprintln!(
        "FINAL: status={:?} err={:?}",
        outcome.progress.status, outcome.progress.error
    );
    eprintln!(
        "TRACK: {:?}",
        outcome
            .track
            .as_ref()
            .map(|t| (&t.title, &t.file_path, t.duration_secs))
    );
    let files: Vec<_> = std::fs::read_dir(&downloads_dir)
        .unwrap()
        .filter_map(|e| e.ok())
        .map(|e| (e.file_name(), e.metadata().map(|m| m.len()).unwrap_or(0)))
        .collect();
    eprintln!("FILES: {files:?}");
    assert_eq!(
        outcome.progress.status,
        auralis_lib::domain::models::DownloadStatus::Completed,
        "download failed: {:?}",
        outcome.progress.error
    );
    let _ = std::fs::remove_dir_all(&tmp);
}
