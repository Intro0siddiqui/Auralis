#!/usr/bin/env bash
# ============================================================================
# Auralis v2 — Dev script
# Default: runs the Tauri-free native UI (`native-ui` / `aur-ui`).
# Legacy Tauri UI is opt-in via TAURI_UI=1.
#
# Environment:
#   TAURI_UI=1              Run legacy `tauri-ui` instead of native UI
#   FEATURES="a,b"          Extra Cargo features to enable
#   PROFILE=release         Optional release run (default: debug)
# ============================================================================
set -euo pipefail

cd "$(dirname "$0")/.."
ROOT=$(pwd)

echo "==> Auralis v2 — Dev mode"
echo "    Working directory: $ROOT"

# Check for required tools
command -v cargo >/dev/null || { echo "ERROR: cargo not installed"; exit 1; }

# Cache guard check
"$ROOT/scripts/cache_guard.sh" || true

TAURI_UI="${TAURI_UI:-0}"
FEATURES="${FEATURES:-}"
PROFILE="${PROFILE:-debug}"
PROFILE_FLAG=""
if [ "$PROFILE" = "release" ]; then
    PROFILE_FLAG="--release"
fi

if [ "$TAURI_UI" = "1" ] || [ "$TAURI_UI" = "true" ]; then
    echo "==> Mode: legacy Tauri UI (tauri-ui)"
    TAURI_FEATURES="tauri-ui"
    if [ -n "$FEATURES" ]; then
        TAURI_FEATURES="$TAURI_FEATURES,$FEATURES"
    fi
    CARGO_ARGS=(run --no-default-features --features "$TAURI_FEATURES")
else
    echo "==> Mode: native UI (default native-ui / aur-ui)"
    CARGO_ARGS=(run)
    if [ -n "$FEATURES" ]; then
        CARGO_ARGS+=(--features "$FEATURES")
    fi
fi

# Run the app
echo "==> Launching in dev mode"
echo "    (UI assets are compiled into the binary for native-ui)"
echo "    (Rust changes require recompile)"
echo
cargo "${CARGO_ARGS[@]}" $PROFILE_FLAG
