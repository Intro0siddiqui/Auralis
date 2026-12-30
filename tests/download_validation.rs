#![cfg(not(feature = "tauri-ui"))]

use auralis_lib::application::attestation::PoTokenService;
use auralis_lib::application::downloads::{DownloadRequest, DownloadService};
use auralis_lib::domain::models::DownloadStatus;
use auralis_lib::infrastructure::media::{Downloader, PoTokenCache};
use std::time::Duration;

fn req(url: &str, title: &str) -> DownloadRequest {
    DownloadRequest {
        url: url.to_string(),
        title: title.to_string(),
        artist: None,
        album: None,
        platform: Some("direct".into()),
        format: None,
        ext: None,
        total_bytes: None,
        thumbnail: None,
        headers: None,
        expected_duration_secs: None,
    }
}

#[tokio::test]
#[ignore]
async fn direct_https_download_probe() {
    let tmp = std::env::temp_dir().join(format!("auralis_dv_direct_{}", uuid::Uuid::new_v4()));
    let downloads_dir = tmp.join("downloads");
    std::fs::create_dir_all(&downloads_dir).unwrap();

    let downloader = Downloader::new(downloads_dir.clone());
    let service =
        DownloadService::new(downloader, downloads_dir.clone()).with_app_data_dir(tmp.clone());
    let cache = PoTokenCache::in_memory().expect("po cache");
    let po = PoTokenService::new(cache);

    let url = std::env::var("DIRECT_URL")
        .unwrap_or_else(|_| "https://download.samplelib.com/mp3/sample-3s.mp3".to_string());
    let progress = service
        .start_download(req(&url, "Sample 3s"), Some(&po), &())
        .await
        .expect("start_download");
    let outcome = service
        .wait_for_settled(progress.id, Duration::from_millis(100), |_| {})
        .await
        .expect("wait");
    eprintln!(
        "DIRECT: status={:?} bytes={} total={:?} error={:?} out={:?}",
        outcome.progress.status,
        outcome.progress.downloaded_bytes,
        outcome.progress.total_bytes,
        outcome.progress.error,
        outcome.progress.output_path
    );
    let files: Vec<_> = std::fs::read_dir(&downloads_dir)
        .unwrap()
        .filter_map(|e| e.ok())
        .map(|e| (e.file_name(), e.metadata().map(|m| m.len()).unwrap_or(0)))
        .collect();
    eprintln!("DIRECT FILES: {files:?}");
    assert_eq!(outcome.progress.status, DownloadStatus::Completed);
    assert!(outcome.progress.output_path.is_some());
    let _ = std::fs::remove_dir_all(&tmp);
}

#[tokio::test]
#[ignore]
async fn bad_content_https_fails_validation_probe() {
    let tmp = std::env::temp_dir().join(format!("auralis_dv_bad_{}", uuid::Uuid::new_v4()));
    let downloads_dir = tmp.join("downloads");
    std::fs::create_dir_all(&downloads_dir).unwrap();

    let downloader = Downloader::new(downloads_dir.clone());
    let service =
        DownloadService::new(downloader, downloads_dir.clone()).with_app_data_dir(tmp.clone());
    let cache = PoTokenCache::in_memory().expect("po cache");
    let po = PoTokenService::new(cache);

    let progress = service
        .start_download(
            req("https://example.com/not-audio.mp3", "Not audio"),
            Some(&po),
            &(),
        )
        .await
        .expect("start_download");
    let outcome = service
        .wait_for_settled(progress.id, Duration::from_millis(100), |_| {})
        .await
        .expect("wait");
    eprintln!(
        "BAD: status={:?} error={:?}",
        outcome.progress.status, outcome.progress.error
    );
    assert_eq!(outcome.progress.status, DownloadStatus::Failed);
    assert!(outcome.progress.error.is_some());
    let _ = std::fs::remove_dir_all(&tmp);
}

#[tokio::test]
#[ignore]
async fn youtube_search_probe() {
    let query = std::env::var("SEARCH_QUERY").unwrap_or_else(|_| "Me at the zoo".to_string());
    let res = auralis_lib::application::resolver::search_youtube(&query, None).await;
    match &res {
        Ok(v) => {
            let arr = v.as_array().cloned().unwrap_or_default();
            eprintln!("SEARCH OK: {} items", arr.len());
            for item in arr.iter().take(3) {
                eprintln!("  {}", item);
            }
        }
        Err(e) => eprintln!("SEARCH ERR: {e}"),
    }
    assert!(res.is_ok());
    assert!(res.unwrap().as_array().is_some_and(|a| !a.is_empty()));
}

#[tokio::test]
#[ignore]
async fn pause_resume_cancel_probe() {
    let url = std::env::var("PROBE_URL")
        .unwrap_or_else(|_| "https://www.youtube.com/watch?v=jNQXAC9IVRw".to_string());
    let tmp = std::env::temp_dir().join(format!("auralis_dv_ctrl_{}", uuid::Uuid::new_v4()));
    let downloads_dir = tmp.join("downloads");
    std::fs::create_dir_all(&downloads_dir).unwrap();

    let downloader = Downloader::new(downloads_dir.clone());
    let service =
        DownloadService::new(downloader, downloads_dir.clone()).with_app_data_dir(tmp.clone());
    let cache = PoTokenCache::in_memory().expect("po cache");
    let po = PoTokenService::new(cache);

    let progress = service
        .start_download(req(&url, ""), Some(&po), &())
        .await
        .expect("start_download");
    eprintln!("CTRL queued id={}", progress.id);

    // Wait until some bytes landed, then pause.
    let mut paused = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    while tokio::time::Instant::now() < deadline {
        if let Some(p) = service.progress(progress.id).await {
            eprintln!(
                "  poll status={:?} bytes={} total={:?} err={:?}",
                p.status, p.downloaded_bytes, p.total_bytes, p.error
            );
            if p.status == DownloadStatus::Completed {
                eprintln!("  completed before pause; nothing to test");
                break;
            }
            if p.status == DownloadStatus::Downloading && p.downloaded_bytes >= 16384 {
                service.pause(progress.id).await.expect("pause");
                paused = true;
                break;
            }
            if p.status == DownloadStatus::Failed {
                panic!("failed before pause: {:?}", p.error);
            }
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(paused, "did not reach Downloading with bytes to pause");

    tokio::time::sleep(Duration::from_millis(800)).await;
    let after_pause = service.progress(progress.id).await.expect("progress");
    eprintln!(
        "PAUSED: status={:?} bytes={} err={:?}",
        after_pause.status, after_pause.downloaded_bytes, after_pause.error
    );
    assert_eq!(after_pause.status, DownloadStatus::Paused);
    let bytes_at_pause = after_pause.downloaded_bytes;
    tokio::time::sleep(Duration::from_millis(800)).await;
    let still_paused = service.progress(progress.id).await.expect("progress");
    assert_eq!(still_paused.status, DownloadStatus::Paused);
    assert_eq!(still_paused.downloaded_bytes, bytes_at_pause);

    service.resume(progress.id).await.expect("resume");
    let mut resumed = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    while tokio::time::Instant::now() < deadline {
        let p = service.progress(progress.id).await.expect("progress");
        eprintln!(
            "  resumed poll status={:?} bytes={} err={:?}",
            p.status, p.downloaded_bytes, p.error
        );
        if p.status == DownloadStatus::Downloading && p.downloaded_bytes > bytes_at_pause {
            resumed = true;
            break;
        }
        if p.status == DownloadStatus::Completed {
            resumed = true;
            break;
        }
        if p.status == DownloadStatus::Failed {
            panic!("failed after resume: {:?}", p.error);
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(resumed, "resume did not make progress");

    service.cancel(progress.id).await.expect("cancel");
    let outcome = service
        .wait_for_settled(progress.id, Duration::from_millis(100), |_| {})
        .await
        .expect("wait after cancel");
    eprintln!(
        "CANCELLED: status={:?} bytes={} error={:?}",
        outcome.progress.status, outcome.progress.downloaded_bytes, outcome.progress.error
    );
    assert_eq!(outcome.progress.status, DownloadStatus::Cancelled);
    let final_files: Vec<_> = std::fs::read_dir(&downloads_dir)
        .unwrap()
        .filter_map(|e| e.ok())
        .map(|e| e.file_name())
        .collect();
    eprintln!("CTRL FINAL FILES: {final_files:?}");
    let _ = std::fs::remove_dir_all(&tmp);
}
