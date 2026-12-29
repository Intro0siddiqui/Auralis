#!/usr/bin/env bash
# ============================================================================
# Auralis v2 — Build script
# Default: builds the native Tauri-free UI (`native-ui` / `aur-ui`).
# Legacy Tauri UI is opt-in via TAURI_UI=1.
#
# Environment:
#   PROFILE=release|debug   Build profile (default: release)
#   TAURI_UI=1              Build legacy `tauri-ui` instead of native UI
#   FEATURES="a,b"          Extra Cargo features to enable
# ============================================================================
set -euo pipefail

cd "$(dirname "$0")/.."
ROOT=$(pwd)

echo "==> Auralis v2 — Build"
echo "    Working directory: $ROOT"

# --- Sanity checks ---------------------------------------------------------
[ -f Cargo.toml ] || { echo "ERROR: Cargo.toml not found"; exit 1; }
command -v cargo >/dev/null || { echo "ERROR: cargo not installed"; exit 1; }

# --- Determine mode, profile, and features --------------------------------
TAURI_UI="${TAURI_UI:-0}"
FEATURES="${FEATURES:-}"
PROFILE="${PROFILE:-release}"
PROFILE_FLAG=""
if [ "$PROFILE" = "release" ]; then
    PROFILE_FLAG="--release"
fi

echo "==> Profile: $PROFILE"
echo "==> Features(extra): ${FEATURES:-<none>}"

if [ "$TAURI_UI" = "1" ] || [ "$TAURI_UI" = "true" ]; then
    echo "==> Mode: legacy Tauri UI (tauri-ui)"
    [ -f tauri.conf.json ] || { echo "ERROR: tauri.conf.json not found (required for TAURI_UI=1)"; exit 1; }
    [ -d ui ]             || { echo "ERROR: ui/ directory not found (required for TAURI_UI=1)"; exit 1; }
    [ -d src/templates ]  || { echo "ERROR: src/templates/ directory not found (required for TAURI_UI=1)"; exit 1; }
    [ -d capabilities ]   || { echo "ERROR: capabilities/ directory not found (required for TAURI_UI=1)"; exit 1; }
    TAURI_FEATURES="tauri-ui"
    if [ -n "$FEATURES" ]; then
        TAURI_FEATURES="$TAURI_FEATURES,$FEATURES"
    fi
    CARGO_ARGS=(build --no-default-features --features "$TAURI_FEATURES")
else
    echo "==> Mode: native UI (default native-ui / aur-ui)"
    CARGO_ARGS=(build)
    if [ -n "$FEATURES" ]; then
        CARGO_ARGS+=(--features "$FEATURES")
    fi
fi

# --- Ensure targets are installed ----------------------------------------
echo "==> Checking rustup targets"
if command -v rustup >/dev/null 2>&1 && rustup target list --installed 2>/dev/null | grep -q "x86_64-unknown-linux-gnu"; then
    echo "    linux x86_64 target: OK"
fi

# --- Cache Guard Check ----------------------------------------------------
"$ROOT/scripts/cache_guard.sh" || true

# --- Build Rust backend ----------------------------------------------------
echo "==> Compiling Rust backend (this may take a few minutes on first run)"
cargo "${CARGO_ARGS[@]}" $PROFILE_FLAG

# --- Collect build output --------------------------------------------------
BIN_EXT=""
case "${OS:-}" in
    Windows_NT) BIN_EXT=".exe" ;;
esac
PROFILE_DIR="$PROFILE"
if [ "$PROFILE" != "release" ]; then
    PROFILE_DIR="debug"
fi
BIN_NAME="auralis${BIN_EXT}"
BUILT_BIN="$ROOT/target/$PROFILE_DIR/$BIN_NAME"

echo "==> Preparing distribution directory"
DIST_DIR="$ROOT/dist"
rm -rf "$DIST_DIR"
mkdir -p "$DIST_DIR"

if [ -f "$BUILT_BIN" ]; then
    cp "$BUILT_BIN" "$DIST_DIR/$BIN_NAME"
    echo "    Binary: $DIST_DIR/$BIN_NAME"
else
    echo "WARN: built binary not found at $BUILT_BIN"
fi

if [ "$TAURI_UI" = "1" ] || [ "$TAURI_UI" = "true" ]; then
    # Legacy Tauri mode: package the external UI files and capabilities.
    cp -r "$ROOT/ui" "$DIST_DIR/ui"
    mkdir -p "$DIST_DIR/capabilities"
    cp "$ROOT/capabilities/"*.json "$DIST_DIR/capabilities/"
    echo "    Copied legacy UI assets and capabilities"
else
    # Native UI assets/templates are compiled into the binary (aur-ui);
    # no external ui/ or capabilities/ copy is needed.
    echo "    Native UI assets are embedded in the binary"
fi

# --- Done ------------------------------------------------------------------
echo
echo "✓ Build complete"
echo "  Distribution: $DIST_DIR"
ls -la "$DIST_DIR" 2>/dev/null || true

# Post-build cache sanity check
"$ROOT/scripts/cache_guard.sh" || true
