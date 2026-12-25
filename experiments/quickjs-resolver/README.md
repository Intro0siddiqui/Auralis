# QuickJS-ng Headless Resolver Prototype (Phase 1)

Standalone proof-of-concept running Auralis's unmodified `ui/js/youtube.js` and `ui/vendor/youtubei.esm.mjs` inside an embedded **QuickJS-ng v0.19.0** runtime (`quickjs-amalgam.c` + minimal pure-C shim, zero `quickjs-libc`, zero Tauri, zero WebView), backed by a shared async `reqwest` client with the SSRF guards from `src/commands/downloads.rs`.

## Build & Run

1. Download and extract `quickjs-amalgam.zip` from `quickjs-ng/quickjs` `v0.19.0` into `embed/`:
   ```bash
   curl -fsSL https://github.com/quickjs-ng/quickjs/releases/download/v0.19.0/quickjs-amalgam.zip -o /tmp/quickjs-amalgam.zip
   unzip -o /tmp/quickjs-amalgam.zip -d experiments/quickjs-resolver/embed
   ```
2. Build the static library:
   ```bash
   cd experiments/quickjs-resolver/embed
   cc -O2 -D_GNU_SOURCE -c quickjs-amalgam.c -o quickjs-amalgam.o
   cc -O2 -D_GNU_SOURCE -c qjs_host_shim.c -o qjs_host_shim.o
   ar rcs libauralis_qjs.a quickjs-amalgam.o qjs_host_shim.o
   ```
3. Run unit tests and the live InnerTube resolution test from the repo root:
   ```bash
   cargo test --manifest-path experiments/quickjs-resolver/Cargo.toml --release
   cargo run --manifest-path experiments/quickjs-resolver/Cargo.toml --release -- experiments/quickjs-resolver/test_innertube.mjs
   ```

## Verified Result (`jNQXAC9IVRw`)
- **Total elapsed (cold boot + load 6 modules + live InnerTube resolve):** `613.56 ms` (`548.7 ms` resolve)
- **Guards verified:** `http://` blocked, non-allowlisted `https://example.com/` blocked, `https://169.254.169.254/` blocked, 2/2 Rust unit tests passing.
- **Stream resolved:** `VISIONOS` InnerTube client returned playable `m4a` (`309288` bytes) with title and thumbnail.
