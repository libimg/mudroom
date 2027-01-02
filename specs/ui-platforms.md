---
title: Unified 6-Target Web & Tauri UI Architecture (Native Rust Core + Unified TS/Web UI)
status: review
summary: Native Rust Core (mud + libimg, Display-P3/HDR) + Unified TypeScript/JS Web UI (web/, Tauri-ready across Web, PWA, macOS, Linux, iOS, Android) with full REST/SSE APIs and Chrome CDP gates.
updated: 2027-01-02
---

# Unified 6-Target Web & Tauri UI Architecture (Native Rust Core + Unified TS/Web UI)

- **Status:** `review` — Architecture, Native Rust Core vs. Unified TypeScript/JS Web UI (`web/`) split, Tauri-only desktop/mobile shell contract, full in-process `/api/*` contract, and Chrome CDP E2E + V8/CSS coverage enforcement.
- **Companion specs:** [`architecture.md`](architecture.md) (4-stage workflow & `libimg` boundary), [`adapters.md`](adapters.md) (6-ecosystem catalog interoperability), [`io-view.md`](io-view.md) (`I/O` View, Locations CRUD, offline file index, Git-model multi-repo sync, Watchers, `M -> N` Ingest, `I/O -> Cull`, & shared `Loupe`/`Compare` viewport), [`catalog-view.md`](catalog-view.md) (`Catalog` View, shared virtualized `ContactSheetGrid`, Tag Hierarchy Explorer CRUD/DnD, instant `search_dsl` & Smart Collections, People/`LinkSuggestion` triage, & **Publish from `Catalog` View**), [`edit.md`](edit.md) (bulk/Stock Edit View), [`people-search.md`](people-search.md) (face regions & provenance), [`search-and-tags.md`](search-and-tags.md) (typed tags & Query DSL), [`feature-map.toml`](feature-map.toml) (machine-readable parity inventory).
- **Grounded codebase surfaces:** `crates/mudroom-ui-core/src/{lib,backend,local_backend,remote_backend,state,layout,catalog,doctor,plan,media}.rs`, `crates/mudroom-server/src/{lib,ui,ui_api}.rs`, `crates/mudroom-server/examples/ui_e2e_harness.rs`, `crates/mudroom-desktop/{Cargo.toml,tauri.conf.json,src/{lib,main,desktop,app}.rs}`, `web/{index.html,tsconfig.json,src/*}`, `crates/mudroom-ui-core/tests/ui_core.rs`, `verifiers/{doctor.sh,compile.sh,test.sh,test_ui_e2e.sh}`, `.github/workflows/{ci.yml,release.yml}`.

---

## 1. Purpose, Core Thesis & Grounded Split

Mudroom delivers one cohesive, local-first photography workflow across **six targets**: **Web**, **PWA**, **macOS**, **Linux**, **iOS**, and **Android** (Tauri-ready).

Multi-platform UIs rot in predictable ways when they split into per-OS UI codebases or push heavy media decoding into JS/WASM:

- **Feature & semantics drift:** Count formulas, status colors, action verbs, and keyboard/touch workflows diverge between desktop, web, and mobile.
- **Slow JS/WASM media pipelines:** Decoding camera RAWs, tone curves, or 40 MP JPEGs in WebAssembly starves browser memory and misses Display-P3/HDR hardware acceleration.
- **Untestable UI surfaces:** Canvas-only UIs cannot be audited natively with DOM accessibility trees, CSS rule coverage, or Chrome CDP user-journey assertions.

Mudroom solves all three structurally through the **Native Rust Core + Unified TypeScript/JS Web UI** split:

1. **Native Rust Core (`mudroom-server` + `libimg`) owns 100% of heavy compute & persistence:**
   - Image decoding/RAW/Metal-Vulkan-CUDA rendering (`libimg`), Display-P3 / Gain-Map HDR preview & `/api/edit/preview` generation, tile/preview caching (`ReadThroughMediaCache`), disk/NAS/cloud I/O (`mudroom-io`), Watchers, SQLite + `.ndjson.gz` CRDT Store (`mudroom-catalog`), and in-process `MudroomRuntime` dispatch inside `crates/mudroom-desktop` (`crates/mudroom-server/src/{ui,ui_api}.rs`, with zero HTTP server or auth cookies in shipped binaries).
2. **Unified TypeScript/JS Web UI (`web/`, zero-dependency ES2022 + `// @ts-check` JSDoc) owns 100% of views & interaction:**
   - One `< 90 KB` initial-load TypeScript-checked UI bundle (`web/`) embedded into `Mudroom` (`mudroom-desktop` Tauri 2 `frontendDist`) renders all 6 views (`Onboarding`, `I/O`, `Catalog`, `Edit`, `People`, `Settings`), virtualized `ContactSheetGrid` (`<img>` with Display-P3/HDR URLs), and `<canvas>`/WebGL2-WebGPU `Loupe`/`Compare` viewport over `TransportBridge` (Tauri IPC `api_request` / `api_upload`, `mud://`, and `mudroom-event` push events on desktop; plus test-only `ui_e2e_harness` for Chrome CDP).
3. **Full Chrome CDP + Real In-Process Runtime E2E Coverage:**
   - Because all views live in clean semantic HTML/CSS/TS, the Chrome CDP E2E verifier exercises every view, subtab, drag-and-drop, edit, and settings flow against the test-only `mudroom-server` `ui_e2e_harness` + SQLite `Library` in headless Chrome while collecting live V8 JS + CSS coverage metrics.

### 1.1 Existing Core & Web Foundation

- **`crates/mudroom-ui-core` (`#![forbid(unsafe_code)]`):**
  - `lib.rs`: Enforces `#[cfg(not(target_arch = "wasm32"))]` strictly on `local_backend`; keeps `backend`, `catalog`, `doctor`, `layout`, `plan`, `media`, `remote_backend`, and `state` `wasm32-unknown-unknown`-clean.
  - `local_backend.rs`: Executes `mudroom-io` transfers (`1 -> N` and `M -> N`), `LibraryStore`, `CatalogCheckout`, `SqliteCatalogStore`, `TransportCatalogStore`, Display-P3 preview/edit rendering, and `scrub_uri_query_secrets`.
  - `layout.rs`: Defines `MOBILE_BREAKPOINT_PX = 720.0`, `TOUCH_TARGET_MIN_PX = 44.0`, `LayoutMode`, `LayoutClass`, `SafeAreaInsets`, `KeyboardInset`, `PlatformCapabilities`, `WebView` (`Onboarding`, `Io`, `Catalog`, `Edit`, `People`, `Settings`), and `UiMode::{Io, Catalog}` (preserving transitional compatibility).
- **`crates/mudroom-server/src/ui.rs` + `crates/mudroom-server/src/ui_api.rs`:**
  - `MudroomRuntime` provides transport-neutral in-process `dispatch(ApiRequest) -> ApiResponse` and `EventSink` push notifications for `mudroom-desktop` (zero TCP port, zero HTTP server, zero auth cookies).
  - Exposes the complete mock-free `/api/*` surface (`library/*`, `io/*`, `plan`, `transfers`, `catalog/*`, `edit/*`, `people/*`, `settings` / `settings/config`, `media/*`, `doctor`, `rpc`, `proposals/*`, `ai/*`) with `Redactor` scrubbing.
- **`web/` (Unified Tauri Desktop/Mobile UI):**
  - Zero-`node_modules` ES2022 modules with strict `// @ts-check` + `web/tsconfig.json`, `web/src/bridge.js` (`TransportBridge`), and darkroom theme tokens (`var(--bg)`, Display-P3 `color(display-p3 ...)`).

---

## 2. Unified 6-Target Architecture & API Boundaries

### 2.1 Layered Core vs. Web UI Split

```text
+------------------------------------------------------------------------+
| Thin Platform Host Shells (6 Targets)                                  |
|   Browser/PWA (web/) | Tauri Desktop (macOS/Linux) | Tauri Mobile      |
|   (iOS WKWebView + Metal / Android WebView + SAF)                      |
+-----------------------------------+------------------------------------+
                                    | TransportBridge: HTTP/SSE (/api/*)
                                    | + Tauri IPC / mud:// custom scheme
                                    v
+------------------------------------------------------------------------+
| Native Rust Core (mudroom-desktop, #![forbid(unsafe_code)])          |
|   crates/mudroom-server/src/ui.rs -> mudroom-ui-core (LocalBackend)    |
|   crates/mudroom-catalog (LibraryStore, CRDT, Edit, Publish, People)   |
|   crates/mudroom-io + libimg (RAW/Display-P3/HDR decode, cache, sync)  |
+-----------------------------------+------------------------------------+
                                    | Zero-I/O Domain Types & Search DSL
                                    v
+------------------------------------------------------------------------+
| crates/mudroom-core (Strictly zero std::fs/net/io/env/thread/time)     |
+------------------------------------------------------------------------+
```

**Boundary rules & Rust 2024 `unsafe_code = "forbid"` isolation:**

1. `crates/mudroom-core` and pure `crates/mudroom-ui-core` modules (`backend`, `catalog`, `doctor`, `layout`, `plan`, `state`) remain strictly zero-I/O (`wasm32`-clean) and `#![forbid(unsafe_code)]`.
2. Every mutating `/api/*` route persists directly through `LibraryStore`, `CatalogState`/`CatalogEvent`, `EditEngine`, `Publish`, `People`, or validated `MudroomConfig`, emits a typed `BackendEvent` on `/api/events`, and scrubs every error/URI through `Redactor`.
3. `mudroom-io`, `mudroom-catalog`, and `mudroom-edit` remain strictly workflow- and view-agnostic primitives; all view navigation, culling hotkeys, and batch workflows reside in `web/` and thin CLI orchestrators.

### 2.2 Complete REST + SSE Contract & Capability Parity

| Workspace View | CLI Counterpart | HTTP/SSE Endpoints (`crates/mudroom-server/src/ui.rs` + `ui_api.rs`) |
|---|---|---|
| **Onboarding & Library** | `mud lib {init, status, remote, sync, import, export, convert, query}` | `GET /api/capabilities`, `GET /api/library/status`, `POST /api/library/{init,open,migrate,merge,split,import}` |
| **`I/O`** (`Locations`, `Watchers`, `Ingest`, `Cull`, `Repos & Sync`) | `mud io {locations, watcher, plan, copy, move, cache}`, `mud lib {remote, sync}` | `GET /api/library/locations`, `POST /api/library/locations/{register,probe,rebind,scan}`, `DELETE /api/library/locations/:id`, `GET /api/io/index`, `GET/POST /api/io/watchers`, `POST /api/io/watchers/:id/{enable,disable,run-once}`, `DELETE /api/io/watchers/:id`, `GET /api/io/cull/sessions`, `POST /api/io/cull/{decide,commit}`, `GET /api/io/cache/status`, `POST /api/io/cache/prune`, `GET /api/io/repo/status`, `POST /api/io/repo/{sync,remotes}`, `DELETE /api/io/repo/remotes/:name`, `POST /api/{plan,transfers}` (`M -> N`) |
| **`Catalog`** | `mud lib {query, export, convert, sync}` | `POST /api/catalog/{open,search,facets,convert,sync}`, `POST /api/catalog/{rate-flag-label,metadata}`, `GET /api/catalog/tag-tree`, `POST /api/catalog/tags`, `GET/POST /api/catalog/collections`, `GET /api/library/link-suggestions`, `POST /api/library/link-suggestions/:id/{confirm,reject}`, `POST /api/catalog/publish`, `POST /api/catalog/variants/fork`, `DELETE /api/catalog/variants/:asset_id/:variant_id` |
| **`Edit`** | `mud edit {apply, match-look, apply-style, auto-level, crop, variants, undo-batch, triage}` | `GET /api/edit/batches`, `POST /api/edit/{apply,match-look,auto-level,crop,undo-batch,preview}` (`preview` renders live `EditDelta` JPEG/WebP/PNG + Display-P3 ICC) |
| **`People`** | `mud lib query {--list-people, --person ...}` | `GET /api/people`, `POST /api/people/{regions,confirm,reject,merge,split}`, `POST /api/people/clusters/{name,dismiss}` |
| **`Settings` & `Doctor`** | `mud doctor`, `.mudroom.toml` | `GET /api/settings` (alias `/api/settings/config`), `PUT /api/settings` (aliases `POST`/`PUT /api/settings/config`, secret-free TOML + `*_env` bindings), `GET /api/config`, `GET/POST /api/doctor` |
| **Media & Events** | Tauri IPC / `mud://` | `GET /api/media/{detail,thumb,preview,full}/:id` (ETag/304 + Display-P3 + `frame_epoch`), `mudroom-event` push sink |

### 2.3 Typed Responsive & Lifecycle Primitives (`mudroom-ui-core/src/layout.rs`)

`crates/mudroom-ui-core/src/layout.rs` defines the pure, `wasm32`-clean responsive layout contract shared between Rust tests and `web/` CSS breakpoints:

- **`LayoutClass`:** `CompactMobile` (`safe_width < 720 pt`), `CompactLandscape` (`safe_width >= 720 && safe_height < 520`), `Tablet` (`720 <= safe_width < 960 && safe_height >= 520`), `Desktop` (`safe_width >= 960 && safe_height >= 520`).
- **`SafeAreaInsets`, `KeyboardInset`, `PlatformCapabilities`, `RegionState`, `WebView`:** Model safe-area insets, non-compounded `bottom_inset = safe_area.bottom.max(keyboard.height_pt)`, coarse-pointer `44x44 pt` touch targets (`TOUCH_TARGET_MIN_PX`), and mutually exclusive region lifecycles (`ColdLoading`, `Empty`, `Populated`, `Error`, `OfflineStale`, `PendingOptimistic`, `ConflictReview`, `QueuedSync`).

---

## 3. 6-Target Host Shells, Surfaces, Secrets & Offline Sync

### 3.1 Target Matrix (macOS, Linux, iOS, Android — plus test-only CDP Harness)

| Dimension | Test Harness (`ui_e2e_harness`) | macOS (Tauri) | Linux (Tauri) | iOS (Tauri Mobile) | Android (Tauri Mobile) |
|---|---|---|---|---|---|
| **UI Bundle** | `web/` served to Chrome CDP only | Embedded `web/` in Tauri `WKWebView` | Embedded `web/` in Tauri `WebKitGTK` | Embedded `web/` in Tauri iOS `WKWebView` | Embedded `web/` in Tauri Android `WebView` |
| **Native Core Bridge** | `fetch` + `EventSource` over `/api/*` | Embedded Rust core (`mudroom-ui-core` + `libimg`) via Tauri IPC / `mud://` | Embedded Rust core via Tauri IPC / `mud://` | Embedded Rust core (`staticlib`) + PhotoKit / Files bridge | Embedded Rust core + SAF (`ACTION_OPEN_DOCUMENT_TREE`) bridge |
| **Color & HDR** | `color(display-p3 ...)` CSS + Display-P3 `<canvas>` + `/api/media/*` & `/api/edit/preview` Display-P3 ICC | Display-P3 + EDR headroom | sRGB / Display-P3 (Wayland color-mgmt) | Display-P3 + EDR headroom | sRGB / P3 (`SurfaceControl`) |
| **Secret Storage** | `*_env` bindings (`Redactor`-scrubbed) | macOS Keychain (`SecItem`) / `*_env` | Freedesktop Secret Service / `*_env` | iOS Keychain | Android Keystore |
| **Safe Area & Keyboard** | `viewport-fit=cover`, `100dvh`, `env(safe-area-inset-*)`, `visualViewport` | Titlebar / notch insets | Window frame / CSD | `UIWindow.safeAreaInsets` non-double-counted | `WindowInsetsCompat` non-double-counted |

### 3.2 Security & Zero-Secret Rules

- **Zero secrets in `/api/settings` (`/api/settings/config`) & `/api/*`:** Never accept, persist, or echo raw bearer tokens, S3 keys, cloud OAuth secrets, or SFTP/SMB passwords — only `*_env` binding names (`validate_env_name`). Every response and event payload passes through `Redactor::scrub` + `scrub_uri_query_secrets`.
- **No shipped HTTP server or auth cookies:** `mudroom-desktop` embeds `web/` directly via Tauri `frontendDist` and dispatches `/api/*` in-process (`MudroomRuntime`), opening zero TCP ports and requiring zero bearer tokens or cookies.
- **Packaging:** `mudroom-desktop` builds native desktop installers/bundles (`.dmg`, `.app.tar.gz`, `.deb`, `.tar.gz`), while `mud` ships as a standalone CLI binary tarball (`bin/mud`) with no bundled `web/` or PWA files.

---

## 4. Verification Gates (Chrome CDP E2E, Coverage, & Pure Core)

1. **Stage 0 (`verifiers/doctor.sh --strict`):** Enforces `feature-map.toml` sync, zero-I/O `mudroom-core`, `#![forbid(unsafe_code)]`, and zero internal symbols.
2. **Stage 1 & 2 (`verifiers/compile.sh --full`, `verifiers/test.sh`):** Validates `mudroom-core` `wasm32-unknown-unknown`, full workspace `clippy -D warnings`, Rust unit tests (`mudroom-ui-core/tests/ui_core.rs`, `mudroom-desktop/src/desktop.rs`), and in-process `MudroomRuntime` API integration tests (`crates/mudroom-server/src/{ui,ui_api}.rs`).
3. **Browser E2E & V8/CSS Coverage (`verifiers/test_ui_e2e.sh`):** Boots the test-only `mudroom-server` `ui_e2e_harness` against a temp SQLite `Library` + image fixtures, exercises every view and subtab across Desktop (`1440x900`) and Mobile (`390x844`) in headless Chrome via CDP, verifies zero console/page/HTTP errors, verifies persistence across reload, verifies zero legacy SW/PWA/auth elements, and reports V8 JS + CSS rule coverage (`Profiler.takePreciseCoverage` & `CSS.stopRuleUsageTracking`).

---

## 5. Non-Goals

- **No JS/WASM reimplementation of `libimg` or `mudroom-catalog`:** All RAW/HDR decoding, Display-P3 rendering, SQLite/CRDT storage, and sync remain exclusively in native Rust.
- **No `node_modules` build bloat in `web/`:** Keep `web/` dependency-free ES2022 modules with strict `// @ts-check` JSDoc types (`< 100 KB` initial bundle).
- **No raw secrets in browser storage or config TOML:** Only `HttpOnly` cookies, OS keychains, and `*_env` identifiers are permitted.
