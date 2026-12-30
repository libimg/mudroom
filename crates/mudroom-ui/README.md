# `mudroom-ui` & `mudroom-ui-core`

100% pure-Rust GPU-rendered UI (`eframe` + `egui` + `egui-wgpu` pinned to `wgpu 30`, matching `libimg`) for Mudroom Transport & Catalog across **Desktop Native**, **Mobile (`< 720 px` `CompactMobile`)**, and **Installable Browser PWA (`wasm32-unknown-unknown`)**.

## Architecture

- **`crates/mudroom-ui-core`**: Strictly `wasm32-unknown-unknown`-clean pure-Rust view-model (`CatalogUiState`, 0 ms `PathTransform` live plan preview (`PlanRow`s), `LayoutMode` responsive breakpoint (`< 720 px`), zero-secret Doctor summary) plus non-blocking `TransportUiBackend` trait (`LocalBackend` on native worker threads, and `RemoteHttpBackend` over HTTP + SSE for the browser PWA or remote native clients).
- **`crates/mudroom-ui`**: `#![forbid(unsafe_code)]` GPU UI with a top-level **`Transport | Catalog`** mode toggle:
  - **Transport**: 1->N Route Builder, Copy/Move mode bar, live `PathTransform` Plan Preview, 4-Pool Telemetry (`SlabPool`, `copy_file_fast`, `StripedReader`, `RateLimiter`), and Doctor strip.
  - **Catalog**: Checkout & Sync bar (`Online` / `Offline · N pending`, Hub URI + optional `--pg-password-env`), Search & 3-Way Facets (`Locations`, hierarchical `Tags`, `Collections`, rating `-1..=5`, pick/reject flags), virtualized Asset Grid + Asset Inspector, and Star-Topology 8-Format Converter drawer (`Lossless`/`Approximate`/`Passthrough` + judgment-call diagnostics).

## 1. Run Native Desktop (`wgpu`: Vulkan / Metal / DX12)

```bash
# Via the unified CLI (auto-discovers .mudroom.toml / config.toml)
cargo run -p mudroom-cli -- ui

# Pre-open a catalog directory or snapshot
cargo run -p mudroom-cli -- ui --catalog /path/to/catalog

# Or directly from the UI crate
cargo run -p mudroom-ui
```

## 2. Build & Serve `wasm32` Installable PWA (`mudroom ui --web`)

Prerequisites:
- `rustup target add wasm32-unknown-unknown`
- `cargo install wasm-bindgen-cli --version 0.2.131` (matching `Cargo.lock`)

Build the PWA bundle into `crates/mudroom-ui/pwa/dist/` and serve it together with the live HTTP + SSE backend (`/api/doctor`, `/api/config`, `/api/plan`, `/api/transfers`, `/api/transfers/{id}/cancel`, `/api/catalog/{config,open,search,facets,convert,sync}`, `/api/events`):

```bash
bash crates/mudroom-ui/pwa/build-wasm.sh
cargo run -p mudroom-cli -- ui --web --open
# Or pre-open a catalog directly in Catalog mode:
cargo run -p mudroom-cli -- ui --web --catalog /path/to/catalog --open
```

By default `mudroom ui --web` binds strictly to `127.0.0.1:7878` (never exposing raw env-var secrets over HTTP). For LAN or Tailscale access, pass `--bind <IP> --allow-remote` and optionally protect `/api/*` with a bearer token env var:

```bash
MUDROOM_UI_TOKEN=... cargo run -p mudroom-cli -- ui --web \
  --bind 0.0.0.0 --allow-remote --auth-token-env MUDROOM_UI_TOKEN
```

If deploying behind a reverse proxy or enabling SharedArrayBuffer/WASM threads later, serve static assets with:
- `Cross-Origin-Opener-Policy: same-origin`
- `Cross-Origin-Embedder-Policy: require-corp`
- `Service-Worker-Allowed: /` and `Cache-Control: no-cache` on `index.html`, `manifest.webmanifest`, and `sw.js`.

## 3. Target Mobile (`iOS` & `Android`)

- **Mobile PWA (zero-install toolchain):** Open the served PWA on iOS Safari (**Share -> Add to Home Screen**) or Android Chrome (**Install App**). Viewport widths `< 720 px` automatically switch to `CompactMobile` with 44 px touch targets and tabbed panels.
- **Native Android (`wgpu` / Vulkan):** Build `crates/mudroom-ui` as a `cdylib` with `eframe`'s `android-game-activity` feature and `cargo-ndk` (`aarch64-linux-android`).
- **Native iOS (`wgpu` / Metal):** Compile `crates/mudroom-ui` for `aarch64-apple-ios` with Xcode / `cargo-lipo` over `winit`'s UIKit backend.
