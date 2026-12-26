//! Auralis v2 - Main Entry Point
//!
//! Launches the native `aur-ui` + `z-graphics` application by default (zero
//! Tauri dependencies), or the legacy Tauri shell when explicitly built with
//! `--no-default-features --features tauri-ui`.

use std::panic;
use tracing::{error, info};
use tracing_subscriber::{fmt, prelude::*, EnvFilter};

fn main() {
    panic::set_hook(Box::new(|panic_info| {
        let payload = if let Some(s) = panic_info.payload().downcast_ref::<&str>() {
            s.to_string()
        } else if let Some(s) = panic_info.payload().downcast_ref::<String>() {
            s.clone()
        } else {
            "Unknown panic payload".to_string()
        };

        let location = if let Some(loc) = panic_info.location() {
            format!("{}:{}:{}", loc.file(), loc.line(), loc.column())
        } else {
            "unknown location".to_string()
        };

        error!(target: "panic", payload = %payload, location = %location, "Application panic occurred");
        eprintln!("PANIC at {}: {}", location, payload);
    }));

    let filter =
        EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info,auralis=debug"));

    tracing_subscriber::registry()
        .with(fmt::layer().with_target(true).with_thread_ids(true))
        .with(filter)
        .init();

    info!("Auralis v2 starting...");
    auralis_lib::run();
    info!("Auralis v2 shutting down gracefully");
}
