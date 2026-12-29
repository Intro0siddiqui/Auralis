//! Media Infrastructure Module
//!
//! Handles audio playback and media downloading.

pub mod aac;
pub mod android_downloads;
pub mod background_service;
pub mod completeness;
pub mod download_webview;
pub mod downloader;
pub mod forensics;
pub mod opus;
pub mod player;
pub mod po_token_cache;
pub mod po_token_harvester;
pub mod qjs_resolver;
pub mod range_topup;
pub mod stream_proxy;
pub mod tags;

pub use aac::AacSource;
#[cfg(target_os = "android")]
pub use download_webview::AndroidDownloadWebViewHost;
pub use download_webview::{
    DesktopDownloadWebViewHost, DownloadWebViewAvailability, DownloadWebViewError,
    DownloadWebViewHost, DownloadWebViewRequest, MockDownloadWebViewHost,
    UnavailableDownloadWebViewHost,
};
pub use downloader::Downloader;
pub use opus::{extract_opus_metadata, OpusSource};
pub use player::AudioPlayer;
pub use po_token_cache::{CachedPoToken, PoTokenCache, PoTokenCacheError};
pub use po_token_harvester::{HarvestedPoToken, PoTokenHarvester};
pub use stream_proxy::StreamProxy;
