# `mudroom-ui` & `mudroom-ui-core`

100% pure-Rust GPU-rendered UI (`eframe` + `egui` + `egui-wgpu` pinned to `wgpu 30`, matching `libimg`) for Mudroom Transport across **Desktop Native**, **Mobile (`< 720 px` `CompactMobile`)**, and **Installable Browser PWA (`wasm32-unknown-unknown`)**.

## Architecture

- **`crates/mudroom-ui-core`**: Strictly `wasm32-unknown-unknown`-clean pure-Rust view-model, 0 ms `PathTransform` live plan preview (`PlanRow`s), `LayoutMode` responsive breakpoint (`< 720 px`), zero-secret Doctor summary (env-var names & presence only), and non-blocking `TransportUiBackend` trait. On non-`wasm32` targets, `LocalBackend` runs `mudroom-transport::TransportEngine` on background worker threads with `CancellationToken` support and 30 Hz coalesced progress snapshots.
- **`crates/mudroom-ui`**: `#![forbid(unsafe_code)]` GPU UI rendering the 1->N Route Builder, Copy/Move mode bar, live `PathTransform` Plan Preview, 4-Pool Telemetry (`SlabPool`, `copy_file_fast`, `StripedReader`, `RateLimiter`), and Doctor strip.

## 1. Run Native Desktop (`wgpu`: Vulkan / Metal / DX12)

```bash
cargo run -p mudroom-ui
```

## 2. Build & Serve `wasm32` Installable PWA (WebGPU + WebGL2 fallback)

Prerequisites:
- `rustup target add wasm32-unknown-unknown`
- `cargo install wasm-bindgen-cli --version 0.2.131` (matching `Cargo.lock`)

Build the PWA bundle into `crates/mudroom-ui/pwa/dist/`:

```bash
bash crates/mudroom-ui/pwa/build-wasm.sh
```

Serve over a secure context (`http://127.0.0.1:8080` or HTTPS). If deploying behind a reverse proxy or enabling SharedArrayBuffer/WASM threads later, serve with:
- `Cross-Origin-Opener-Policy: same-origin`
- `Cross-Origin-Embedder-Policy: require-corp`
- `Service-Worker-Allowed: /` and `Cache-Control: no-cache` on `index.html`, `manifest.webmanifest`, and `sw.js`.

Wave 1 ships `PreviewBackend` in the browser PWA (0 ms live `PathTransform` preview + route validation); Wave 2 connects the PWA directly to `mudroom serve` over HTTP/SSE.

## 3. Target Mobile (`iOS` & `Android`)

- **Mobile PWA (zero-install toolchain):** Open the served PWA on iOS Safari (**Share -> Add to Home Screen**) or Android Chrome (**Install App**). Viewport widths `< 720 px` automatically switch to `CompactMobile` with 44 px touch targets and tabbed panels.
- **Native Android (`wgpu` / Vulkan):** Build `crates/mudroom-ui` as a `cdylib` with `eframe`'s `android-game-activity` feature and `cargo-ndk` (`aarch64-linux-android`).
- **Native iOS (`wgpu` / Metal):** Compile `crates/mudroom-ui` for `aarch64-apple-ios` with Xcode / `cargo-lipo` over `winit`'s UIKit backend.
