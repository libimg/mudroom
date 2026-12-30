---
title: Unified 5-Platform UI Architecture & Anti-Drift Enforcement
status: review
summary: Single mudroom-ui-core and egui/wgpu UI across Android, iOS, PWA, macOS, and Linux with structural anti-drift, geometry, CDP, and CI enforcement.
updated: 2026-12-30
---

# Unified 5-Platform UI Architecture & Anti-Drift Enforcement

- **Status:** `review` — Architecture, platform shell contracts, layout invariants, and multi-tier anti-drift enforcement blueprint ready for owner sign-off prior to implementation.
- **Companion specs:** [`architecture.md`](architecture.md) (4-stage workflow & `libimg` boundary), [`adapters.md`](adapters.md) (6-ecosystem catalog interoperability), [`io-view.md`](io-view.md) (`I/O` View, Locations CRUD, offline file index, Git-model multi-repo sync, Watchers, `M -> N` Ingest, Photo-Mechanic-speed `I/O -> Cull`, & shared `LoupeDetailView` / `CompareView`), [`catalog-view.md`](catalog-view.md) (`Catalog` View, shared GPU-virtualized `ContactSheetGrid`, Tag Hierarchy Explorer CRUD/DnD, instant `search_dsl` & Smart Collections, People/`LinkSuggestion` triage, & **Publish from `Catalog` View**), [`edit.md`](edit.md) (bulk/Stock Edit View), [`people-search.md`](people-search.md) (face regions & provenance), [`search-and-tags.md`](search-and-tags.md) (typed tags & Query DSL), [`feature-map.toml`](feature-map.toml) (machine-readable parity inventory).
- **Grounded codebase surfaces:** `crates/mudroom-ui-core/src/{lib,backend,local_backend,remote_backend,state,layout,catalog,doctor,plan}.rs`, `crates/mudroom-ui/src/{app,theme,catalog_panel,web,lib,main}.rs`, `crates/mudroom-ui/pwa/{index.html,manifest.webmanifest,sw.js,build-wasm.sh,icon.svg}`, `crates/mudroom-cli/src/ui.rs`, `crates/mudroom-cli/tests/ui_web.rs`, `verifiers/{doctor.sh,compile.sh,test.sh,test_verifiers.py}`, `.github/workflows/{ci.yml,bench.yml}`.

---

## 1. Purpose, Core Thesis & Grounded Baseline

Mudroom must deliver one cohesive, local-first photography workflow across **five targets**: **Android**, **iOS**, **PWA (`wasm32`)**, **macOS**, and **Linux**.

Multi-platform UIs rot in predictable ways when they split into separate per-OS codebases or unguarded HTML/CSS/native-WebView layers:

- **Feature & semantics drift:** Count formulas, status colors, action verbs, and keyboard/touch workflows diverge between desktop, web, and mobile.
- **Host/WebView compounding bugs:** Native scroll containers or keyboard-resize hooks collide with inner viewport resize logic, crushing forms or leaving unpainted gesture-bar strips.
- **Silent layout regressions:** Narrow phone widths, keyboard-up half-heights, foldables, and fractional DPI scaling introduce overlaps, clipped labels, and unreachable controls whenever automated tests check only one desktop size.
- **UI-thread stalls & flicker:** Blocking network/disk reads on render frames, non-virtualized lists, and stale Service Worker caches turn fast engines into sluggish apps.

Mudroom avoids this structurally through two core invariants:

1. **One Rust/GPU UI codebase (`mudroom-ui-core` + `mudroom-ui`):** **`mudroom-ui` (`mud ui`) is the default set of views shipped with Mudroom** — every built-in workspace/view (`I/O` [`UiMode::Io`], `Catalog`, `Search`, `People`, `Edit` [single-image / detail view with built-in change batching], `Settings` [`UiMode::Settings`], plus `Doctor`) lives in a single zero-I/O `mudroom-ui-core` view-model and renders through one `egui` + `wgpu` renderer (`mudroom-ui`) hosted inside thin platform shells, while `mudroom-io`, `mudroom-catalog`, and `mudroom-edit` stay strictly UI-, view-, and workflow-agnostic primitives.
2. **Structural enforcement over prose discipline:** Every historical visual, touch, performance, and cross-platform failure mode maps to a compile-time invariant, headless `egui` geometry/contrast assertion, live browser CDP gate, or CI matrix check.

### 1.1 Existing Mudroom UI Baseline

Mudroom's current implementation already establishes the foundation:

- **`crates/mudroom-ui-core` (`#![forbid(unsafe_code)]`):**
  - `crates/mudroom-ui-core/src/lib.rs`: Enforces `cfg(not(target_arch = "wasm32"))` strictly on `local_backend`; keeps `backend`, `catalog`, `doctor`, `layout`, `plan`, `remote_backend`, and `state` `wasm32-unknown-unknown`-clean.
  - `crates/mudroom-ui-core/src/backend.rs`: Defines `TransportUiBackend`, `PreviewBackend`, `BackendEvent`, `TransferSnapshot`, `TransferRunState`, `DestLaneProgress`, `LaneStatus`, `PoolTelemetry`, `PROGRESS_COALESCE_INTERVAL_MS` (`33 ms` / ~30 Hz), and `MAX_RECENT_ERRORS` (`32`).
  - `crates/mudroom-ui-core/src/local_backend.rs`: Runs native worker threads for `mudroom-io` transfers, `CatalogCheckout`, `SqliteCatalogStore`, `PostgresCatalogStore`, and `scrub_uri_query_secrets`.
  - `crates/mudroom-ui-core/src/remote_backend.rs`: Implements `RemoteHttpBackend` over `ureq` (native) and `web_sys::EventSource` + `fetch` (`wasm32`) with bounded SSE buffering (`MAX_BUFFERED_SSE = 256`).
  - `crates/mudroom-ui-core/src/layout.rs`: Defines `MOBILE_BREAKPOINT_PX = 720.0`, `TOUCH_TARGET_MIN_PX = 44.0`, `LayoutMode::{Desktop, CompactMobile}`, `UiMode::{Transport, Catalog}`, `MobileTab`, and `CatalogMobileTab`.
  - `crates/mudroom-ui-core/src/state.rs`, `plan.rs`, `catalog.rs`, `doctor.rs`: Own `UiState`, `RouteBuilderState`, 0 ms `PathTransform` live `PlanPreview`, `CatalogUiState` (8 `CatalogFormatUi` formats + `CatalogFidelityTier`), and zero-secret `DoctorSummary` (`scrub_uri_userinfo_password`, `check_endpoint_credential_isolation`).
- **`crates/mudroom-ui` (`#![forbid(unsafe_code)]`):**
  - `crates/mudroom-ui/src/lib.rs` & `main.rs`: Launch `eframe::Renderer::Wgpu` (`1240x820`, min `360x600`) backed by `LocalBackend`.
  - `crates/mudroom-ui/src/web.rs`: Exposes `WebHandle` (`#[wasm_bindgen]`) mounting `eframe::WebRunner` (WebGPU with WebGL2 fallback) over `RemoteHttpBackend::same_origin()`.
  - `crates/mudroom-ui/src/app.rs`, `theme.rs`, `catalog_panel.rs`: Render `Transport` and `Catalog` workspaces with `MudroomPalette` dark/light semantic helpers (`run_state_color`, `lane_status_color`, `health_color`, `plan_action_color`, `fidelity_color`, `checkout_mode_color`) and initial headless `egui::Context::run_ui` horizontal-bounds tests across 8 viewports.
  - `crates/mudroom-ui/pwa/`: Contains `index.html` (`viewport-fit=cover`, `100dvh`, `touch-action: none`, auth overlay, install bar), `manifest.webmanifest`, `sw.js` (`CACHE_NAME = 'mudroom-ui-shell-v2'`), `icon.svg` + PNG/ICO icon suite, and `build-wasm.sh`.
- **`crates/mudroom-cli/src/ui.rs`:** Serves `mud ui` (native) and `mud ui --web` (`tiny_http` static PWA + JSON/SSE `/api/*` server with traversal jail, `Redactor` secret scrubbing, `--allow-remote`, and `--auth-token-env`).

**Gaps closed by this spec:** (1) replacing legacy `Transport` with the user-facing **`I/O`** (`UiMode::Io`) label and expanding `UiMode` to cover all top-level Mudroom views (`I/O`, `Catalog`, `Search`, `People`, `Edit` — the single-image / detail view with built-in change batching — `Settings` [`UiMode::Settings`] with a first-class Keyboard Shortcuts section, + `Doctor`), (2) replacing binary `LayoutMode` with 4-tier `LayoutClass` + orthogonal `short_height` + `SafeAreaInsets` + `KeyboardInset` + `PlatformCapabilities`, (3) adding isolated Android/iOS/macOS/Linux native shell contracts, (4) upgrading `.take(...)` list slices to full `ScrollArea::show_rows` virtualization, and (5) building the 5-layer anti-drift and anti-regression gate suite.

---

## 2. Unified 5-Platform Architecture

### 2.1 Layered Crate Boundaries

```text
+------------------------------------------------------------------------+
| Thin Platform Host Shells (Platform-specific I/O, lifecycle, surfaces) |
|   Linux (winit/Wayland/X11) | macOS (winit/AppKit) | PWA (index.html)  |
|   Android (GameActivity shim) | iOS (winit or UIKit/Metal host shim)   |
+-----------------------------------+------------------------------------+
                                    | Normalized FrameContext
                                    | (SafeAreaInsets, KeyboardInset,
                                    |  PlatformCapabilities, FileBridge)
                                    v
+------------------------------------------------------------------------+
| crates/mudroom-ui (Single egui + wgpu immediate-mode GPU renderer)     |
|   app.rs | theme.rs | io/catalog/search/people/edit panels | web.rs    |
|   Strictly #![forbid(unsafe_code)]                                     |
+-----------------------------------+------------------------------------+
                                    | UiState, Commands, Events (30 Hz)
                                    v
+------------------------------------------------------------------------+
| crates/mudroom-ui-core (Zero-I/O on pure modules, wasm32-clean)        |
|   state.rs | layout.rs | plan.rs | doctor.rs | catalog.rs              |
|   TransportUiBackend trait  --->  LocalBackend | RemoteHttpBackend     |
|   Strictly #![forbid(unsafe_code)]                                     |
+-----------------------------------+------------------------------------+
                                    | Domain types, Search DSL, PathTransform
                                    v
+------------------------------------------------------------------------+
| crates/mudroom-core (Strictly zero std::fs/net/io/env/thread/time)     |
|   Strictly #![forbid(unsafe_code)]                                     |
+------------------------------------------------------------------------+
```

**Boundary rules & Rust 2024 `unsafe_code = "forbid"` isolation:**

1. `crates/mudroom-core` and pure `crates/mudroom-ui-core` modules (`backend`, `catalog`, `doctor`, `layout`, `plan`, `state`) remain strictly zero-I/O (`wasm32`-clean) and `#![forbid(unsafe_code)]`.
2. `crates/mudroom-ui` remains strictly `#![forbid(unsafe_code)]` with **zero platform-specific layout forks**: all 5 targets invoke the same `MudroomApp::render_ui` driven solely by `LayoutClass`, `short_height`, `SafeAreaInsets`, `KeyboardInset`, and `PlatformCapabilities`.
3. **Android & iOS FFI / `unsafe` isolation:** Root `Cargo.toml` sets `[workspace.lints.rust] unsafe_code = "forbid"` and `verifiers/doctor.sh` enforces `#![forbid(unsafe_code)]` + zero `unsafe` across all workspace crates. In Rust 2024, `android-activity`'s `#[unsafe(no_mangle)] fn android_main(AndroidApp)` and an iOS C-ABI `staticlib` entrypoint (`#[unsafe(no_mangle)] pub extern "C"`) require an `unsafe` attribute. Therefore:
   - Keep `mudroom-core`, `mudroom-catalog`, `mudroom-io`, `mudroom-cli`, `mudroom-ui-core`, and `mudroom-ui` 100% `unsafe`-free (`#![forbid(unsafe_code)]`).
   - Enable optional `eframe/android-game-activity` behind a feature flag on `mudroom-ui` when needed, and confine `#[unsafe(no_mangle)]` / JNI / `CAMetalLayer` host entrypoints strictly to dedicated thin host-shim crates (`mudroom-android-host`, `mudroom-ios-host`, or `winit`'s iOS `main` wrapper) explicitly excluded from the zero-`unsafe` check via a narrow allowlist in `verifiers/doctor.sh` (zero domain/UI logic in those shims).
4. Native platform bridges (file pickers, Keychain/Keystore, share sheets, camera/SD mount detection) sit behind non-blocking request/event traits (`PlatformFileBridge`, §3.3) injected at startup alongside `TransportUiBackend` — never compiled into `mudroom-ui-core`'s pure state modules.

### 2.2 `TransportUiBackend` & Capability Parity (`io`, `catalog`, `search`, `people`, `edit`, `settings`)

Mudroom's top-level capabilities follow one unified grammar across CLI and UI (existing implemented CLI commands are listed separately from `[planned]` expansions):

| `UiMode` | CLI Counterpart | Core Capabilities Rendered | Local vs. Remote Backend |
|---|---|---|---|
| **`I/O`** (`UiMode::Io`, *supersedes `Transport`*) | Landed: `mud io {plan, copy, move, watch, preview-remote, status, bench}`; `[planned]`: `mud io {locations, watchers, cache, export, publish, book}` ([`io-view.md`](io-view.md)) | Locations CRUD + offline path/file index + per-file replica/cache residency matrix, persisted Watchers CRUD, queued human filter requests & Photo-Mechanic-speed **`Cull`** (reusing the two shared canvas components: **`ContactSheetGrid`** in [`catalog-view.md`](catalog-view.md) §2 and **`LoupeDetailView` / `CompareView`** in [`io-view.md`](io-view.md) §7.2), `M -> N` deduplicated Ingest Composer (also using `ContactSheetGrid`) & 0 ms `PathTransform` preview, Git-model multi-repo `Repos & Sync`, and 4-pool telemetry | `LocalBackend` executes directly; `RemoteHttpBackend` previews at 0 ms in-WASM & dispatches jobs over HTTP/SSE |
| **`Catalog`** | Landed: `mud catalog {inspect, init, convert, merge, verify, checkout, sync}`; `[planned]`: tag hierarchy batch/collection/link/publish cmds (`mud catalog publish` / `mud io publish`, [`catalog-view.md`](catalog-view.md) §8) | Online/Offline checkout status & Hub sync shortcut, shared GPU-virtualized **`ContactSheetGrid`** ([`catalog-view.md`](catalog-view.md) §2) + shared **`LoupeDetailView` / `CompareView`** (`Io`/`Catalog`/`Edit`), **Tag Hierarchy Explorer** (full CRUD + drag-and-drop matrix), instant `search_dsl` & 1-click Smart Collections, Static/Container Collections, People cluster & `LinkSuggestion` triage, **Publish from `Catalog` View** (arbitrary selection/collection/tag/`search_dsl` -> `libimg` render + `mudroom-io` WAL -> Filesystem/NAS, `gdrive`/Cloud, `Google Photos`, `Apple Photos`, `Flickr`, extensible adapters + incremental `PublishRecord` provenance, [`catalog-view.md`](catalog-view.md) §8), and 8-format star-topology converter | `LocalBackend` (`SqliteCatalogStore`/`PostgresCatalogStore`); `RemoteHttpBackend` (`/api/catalog/*`) |
| **`Search`** | Landed: `mud catalog {search, tag}` | Unified `mudroom-core::search_dsl` query bar with live syntax validation, `--explain` AST inspector, provenance filter (`human`/`auto`/`rejected`), smart collections | `search_dsl` parses at 0 ms on all 5 targets; queries execute on `LocalBackend` or `/api/catalog/search` |
| **`People`** | `[planned]` `mud catalog` people/region flows ([`people-search.md`](people-search.md)) | Cluster browser, named person merge/split/rename, oriented `[x, y, w, h]` `FaceRegion` overlay (`mwg-rs:Regions`), dismiss/confirm provenance actions | Thumbnail + region overlays streamed via bounded proxy/ROI endpoints; mutations emit idempotent `CatalogOp`s |
| **`Edit`** *(single-image / detail view + batch sync)* | `[planned]` `mud edit {apply, sync, match-look, fit-style, batch}` ([`edit.md`](edit.md)) | Doubles as the single-image **Detail / Loupe** view using the **same shared `LoupeDetailView` / `CompareView`** component as `I/O -> Cull` and `Catalog` ([`io-view.md`](io-view.md) §7.2; EXIF/tag inspector, `libimg-wgpu` loupe + Histogram/Waveform/Vectorscope, 5-card Stock Edit Inspector, Speed-Edit / mobile scrub drawer) **and** supports batching/syncing edits across selected photos or the Filmstrip (no separate or duplicate Loupe implementation) | Native uses `libimg-wgpu` local GPU; PWA delegates heavy RAW/style solves to host `mud ui --web` & renders proxies |
| **`Settings`** (`UiMode::Settings`) | Landed: `mud doctor`; `[planned]`: `mud config {shortcuts, cache, sync}` | First-class **Keyboard Shortcuts** editor (searchable, customizable, conflict-checked bindings grouped by Global / `I/O` Cull / `Catalog` / `Edit` + reset-to-defaults), Appearance/Theme (`MudroomPalette`), Read-Through Cache & Multi-Repo Sync defaults, View-owned Tag/Badge presets, and `Doctor` health (§2.5) | Local settings persist in View/user config (`.mudroom.toml` / browser local preferences — zero secrets, never in `mudroom-catalog`) |

`Doctor` (`mud doctor`) remains globally accessible from the top chrome health badge (`Doctor: R/T Ready`) and dedicated inspection sheet/tab (`crates/mudroom-ui/src/app.rs`), never duplicating or hiding credential-isolation diagnostics.

### 2.3 Typed Responsive & Lifecycle Primitives (`mudroom-ui-core`)

To eliminate loose booleans, stale breakpoints, and contradictory loading/error banners, `crates/mudroom-ui-core/src/layout.rs` and `state.rs` evolve to model the domain explicitly:

```rust
/// 4-tier responsive layout classification derived from `safe_rect` dimensions.
/// Note: `short_height` (`safe_height_pt < 520.0 || keyboard.visible`) is orthogonal so
/// portrait keyboard-up viewports (e.g. `443x511`) remain `CompactMobile` rather than
/// flipping into multi-column landscape layouts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LayoutClass {
    /// `safe_width < 720 pt` (portrait phones, or landscape phones whose side cutouts reduce
    /// safe width below 720 pt). Single column, thumb nav, >= 44 pt touch targets.
    CompactMobile,
    /// `safe_width >= 720 pt && safe_height < 520 pt` (phone landscape / short foldable).
    /// Collapses top chrome into scrollable flow so forms/loupe stay above the fold.
    CompactLandscape,
    /// `720 pt <= safe_width < 960 pt && safe_height >= 520 pt` (foldables, tablet portrait,
    /// narrow split panes). 2-column grid.
    Tablet,
    /// `safe_width >= 960 pt && safe_height >= 520 pt` (desktop, wide tablet landscape).
    /// Multi-pane / 3-column layout.
    Desktop,
}

/// Host-normalized display cutout & system-bar safe insets in logical points (pt).
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct SafeAreaInsets {
    pub top: f32,
    pub bottom: f32,
    pub left: f32,
    pub right: f32,
}

/// Normalized virtual-keyboard occlusion inset in logical points (pt).
/// Host shells MUST subtract any OS viewport shrink already applied to `screen_rect`
/// so `keyboard_inset` is NEVER double-counted.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct KeyboardInset {
    pub height_pt: f32,
    pub visible: bool,
}

/// Host-injected runtime capabilities controlling picker/share/backend availability.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlatformCapabilities {
    pub coarse_pointer: bool,
    pub has_directory_picker: bool,
    pub has_share_sheet: bool,
    pub has_local_backend: bool,
    pub supports_hdr_edr: bool,
}

/// Mutually exclusive per-region lifecycle state (never render loading + error simultaneously).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RegionState {
    ColdLoading,
    Empty { filtered: bool },
    Populated { total: usize, loaded: usize },
    Error { message: String, retryable: bool, has_cached: bool },
    OfflineStale { pending_ops: usize, as_of_label: String },
    PendingOptimistic { op_id: u64, resolving: bool },
    ConflictReview { pending_conflicts: usize },
    QueuedSync { pending_ops: usize },
}
```

**State rules:**
- `LayoutClass::from_safe_viewport(safe_width_pt, safe_height_pt)` replaces binary `LayoutMode::from_viewport_width` (returning `CompactMobile` when `safe_width < 720.0`, `CompactLandscape` when `safe_width >= 720.0 && safe_height < 520.0`, `Tablet` when `720.0 <= safe_width < 960.0 && safe_height >= 520.0`, and `Desktop` otherwise, with non-finite fallback to `Desktop`).
- `is_short_height(safe_height_pt, keyboard)` is orthogonal: `true` whenever `safe_height_pt < 520.0 || keyboard.visible` across **all** `LayoutClass` variants, matching and preserving `crates/mudroom-ui/src/app.rs:105` (`short_height`) for portrait keyboard-up viewports (`443x511`, `390x420`).
- **Single non-compounded inset rule:** Because `keyboard.height_pt` on iOS/Android is measured from the physical screen bottom (overlapping the home indicator / gesture bar), the effective bottom margin applied once at the outer `MudroomApp::render_ui` frame is `bottom_inset = safe_area.bottom.max(keyboard.height_pt)` (never summed!). Nested cards, drawers, and scroll areas never add extra bottom reserve padding.
- Every region renders **exactly one** `RegionState` at a time (`ColdLoading` is strictly gated on `!has_error && !has_cached`).

### 2.4 View-Owned Tag Bindings, Workflow Coordination & Strict Catalog Separation

**`mudroom-ui` (`mud ui`) is the default set of views shipped with Mudroom.**
Every built-in workspace/view (`I/O`, `Catalog`, `Search`, `People`, `Edit`,
`Settings`, plus `Doctor`) — and any custom UI or CLI view — holds workflow logic and
cross-engine coordination (tag bindings, culling flows, and `SmartPreview` vs.
on-demand full-RAW fetch orchestration), while `mudroom-io`, `mudroom-catalog`,
and `mudroom-edit` remain strictly **workflow-agnostic primitives**:

- **`mudroom-catalog` holds raw typed KV tags only:** `mudroom-catalog` stores
  only assets, edits, collections, and raw view-agnostic `TagKey`/`TagValue`
  assertions + HLC/CRDT provenance (`cull|flag`, `cull|label`, `cull|rating`,
  `ingest|batch`, `ingest|source`, `ingest|at`, custom `ns|key`). It **MUST NOT**
  store view definitions, view layouts, hotkey/control bindings, staging-lane
  schemas, smart-preview fetch policies, or single-slot workflow buckets
  (`Previous Import`, `Inbox`, `Edit Queue`).
- **`mudroom-io` & `mudroom-edit` stay workflow-agnostic:** `mudroom-io`'s `io
  <-> catalog` ingest hook may stamp raw ingest provenance KV tags
  (`ingest|batch`, `ingest|source`, `ingest|at`) during ingest, and
  `mudroom-edit` runs edits over caller-supplied inputs, without baking workflow
  queues, preview policies, or view state into `mudroom-io`, `mudroom-catalog`,
  or `mudroom-edit`.
- **Views hold workflow coordination & resolution/fetch orchestration:**
  `mudroom-ui` (and custom views) coordinate across `mudroom-io`,
  `mudroom-catalog`, and `mudroom-edit` — deciding *when* to serve `< 1 ms`
  embedded previews or local `SmartPreview`s/proxies (grid browsing,
  Photo-Mechanic-speed `I/O -> Cull`, bulk proxy edits) vs. *when* to lazily
  escalate resolution or pull full RAW originals on demand via `mudroom-io`
  (`frame_epoch`-canceled dwell escalation, `1:1` `LoupeDetailView` / `Edit`
  zoom, or final publish/export — see [`io-view.md`](io-view.md) §7.2–§7.3).
  `I/O -> Cull` and `Edit` reuse the **exact same `LoupeDetailView` /
  `CompareView`** GPU component (`mudroom-ui` `loupe` module).
- **Views declare exact tag bindings & `SmartPredicate`s:** In
  `mudroom-ui-core` / `mudroom-ui` (and any custom view), each view explicitly
  declares its tag bindings, hotkey/action mappings, and filter predicates
  against the catalog:
  - A flag-only culling view binds exclusively to `cull|flag` (`pick` / `reject`
    / `none`) via `SmartPredicate` queries (`flag:pick`, `flag:unflagged`).
  - A color-only select view binds exclusively to `cull|label` (e.g., mapping
    hotkeys/chips to `green` / `red` / `blue`).
  - A combined triage view reads, renders, and writes `cull|flag`, `cull|label`,
    and `cull|rating` (or custom `ns|key` tags) together.
  - A multi-batch ingest queue view groups and filters assets by querying raw
    `ingest|batch` + `ingest|at` tags via `SmartPredicate`, rather than relying
    on a hardcoded `Previous Import` or `Inbox` bucket inside `mudroom-catalog`.
- **Pluggable custom views:** Custom UI or CLI views plug into the exact same
  `TagKey`/`TagValue`, `SmartPredicate`, and workflow-agnostic engine APIs with
  zero schema changes in `mudroom-catalog`.

### 2.5 `Settings` View & Keyboard Shortcuts (`UiMode::Settings`)

`UiMode::Settings` provides one consistent, cross-platform settings workspace across Desktop, Tablet, Mobile, and PWA (accessible from the top/header gear control or `Cmd/Ctrl+,`):

1. **Keyboard Shortcuts (First-Class Section):**
   - **Searchable & Scope-Grouped Registry:** Lists every action grouped cleanly by **Global** (`Cmd/Ctrl+1`–`6` view switch, `Cmd/Ctrl+,` Settings, `Undo`/`Redo`), **`I/O` Cull** (`P`/`X`/`U`, `0`–`5`, `6`–`9` colors, `G`/`Space`/`C`/`Z`/`E`, `auto_advance`), **`Catalog`** (`T` quick-tag, `B` target collection, `F2` rename, `Cmd/Ctrl+Shift+S` Smart Collection, `Cmd/Ctrl+A`), and **`Edit`** (Speed-Edit hold-keys, `Before|After`, `R` crop, `I`/`H`/`J`/`F` overlays).
   - **Click-to-Rebind & Conflict Checking:** Clicking any shortcut captures the next chord (`Key` + modifiers) and validates against active overlapping scopes (`Global` + current View). On collision, it highlights the conflicting action inline with **Swap / Reassign / Cancel** rather than silently shadowing bindings.
   - **Reset & View-Only Storage:** Offers per-binding and **Reset All to Defaults** (`0 ms` immediate effect). Custom shortcuts live strictly inside View/user config (`mudroom-ui-core` `ShortcutMap` / `.mudroom.toml` `[ui.shortcuts]`, never inside `mudroom-catalog`), and `CompactMobile` surfaces read-only shortcut reference + hardware-keyboard support without clutter.
2. **Appearance, Read-Through Cache, Sync & View Tag Presets:**
   - **Theme & Layout:** `Dark | Light | System` (`0 ms` `MudroomPalette` + PWA `theme-color` switch), thumbnail filename/replica-dot defaults.
   - **Read-Through Cache & Multi-Repo Sync Defaults:** `ReadThroughMediaCache` budget ceiling (`ReadThroughCacheStatus`), `±K` neighbor prefetch radius, `dwell_escalate_ms` (`120 ms` default), opportunistic background sync interval, and unpinned cache purge CTA ([`io-view.md`](io-view.md) §3–4).
   - **View Tag Presets:** Rebind View-owned KV tags & badge slots (`cull|flag`, `cull|rating`, `cull|label`, custom `ns|key`) for `I/O -> Cull` and `Catalog` `ContactSheetGrid` cards without touching `mudroom-catalog` schema.
   - **`Doctor` Health & Diagnostics:** Embeds `DoctorSummary` (`check_endpoint_credential_isolation`, `libimg` feature readiness, active `sw.js` build hash, and backend status) cleanly with zero secrets.

---

## 3. 5-Platform Host Shells, Surfaces, Secrets & Offline Sync

### 3.1 Platform Matrix (Android, iOS, PWA, macOS, Linux)

| Dimension | Linux | macOS | PWA (`wasm32`) | Android | iOS |
|---|---|---|---|---|---|
| **Host Shell** | `winit` (Wayland / X11) via `eframe` | `winit` (AppKit) via `eframe` | Browser DOM (`crates/mudroom-ui/pwa/index.html` + `WebHandle`) | `android-activity` (`GameActivity` shim crate) + thin Kotlin `MainActivity` | `winit` iOS wrapper or `UIKit` (`MTKView`/`CAMetalLayer`) + isolated `staticlib` C-ABI shim |
| **`wgpu` Surface** | Vulkan (fallback GLES3) | Metal (`CAMetalLayer`) | WebGPU (fallback WebGL2) | Vulkan 1.1+ (fallback GLES3) | Metal (`CAMetalLayer`) |
| **Color & HDR** | sRGB / Display P3 (Wayland color-mgmt) | Display P3 + EDR headroom (`CAMetalLayer`) | `sRGB` / P3 canvas (`color-scheme: light dark`) | sRGB / P3 (`SurfaceControl`) | Display P3 + EDR headroom |
| **Backend Mode** | `LocalBackend` + optional `RemoteHttpBackend` | `LocalBackend` + optional `RemoteHttpBackend` | `RemoteHttpBackend` (same-origin from local or remote `mud ui --web`) | `LocalBackend` (on-device SD/USB-C) + `RemoteHttpBackend` | `LocalBackend` (sandboxed imports/USB) + `RemoteHttpBackend` |
| **File Pickers & Ingress** | XDG Desktop Portal / `rfd` + direct path mounts | `NSOpenPanel` / `NSSavePanel` + security-scoped bookmarks | File System Access API (`showDirectoryPicker`) + `<input type="file">` fallback | Storage Access Framework (`ACTION_OPEN_DOCUMENT_TREE` / `OPEN_DOCUMENT`) + MediaStore URI bridge | `UIDocumentPickerViewController` (folder/files) + PhotosPicker + `UIActivityViewController` Share |
| **Secret Storage** | Freedesktop Secret Service (`org.freedesktop.secrets`) / env vars | macOS Keychain (`SecItem`) / env vars | `HttpOnly; SameSite=Strict; Path=/api` session cookie (or non-persisted memory token); **zero** `localStorage` secrets | Android Keystore (`AES/GCM`) + Jetpack DataStore / Tink | iOS Keychain (`kSecAttrAccessibleAfterFirstUnlockThisDeviceOnly`) |
| **Safe Area & Keyboard** | Window frame / client-side CSD | Titlebar / notch (`NSScreen.safeAreaInsets`) | `viewport-fit=cover`, `100dvh`, `env(safe-area-inset-*)`, `visualViewport` | `WindowInsetsCompat` (`systemBars()` \| `displayCutout()`, `ime()` subtraction) | `UIWindow.safeAreaInsets` + `UIKeyboardWillChangeFrame` (non-double-counted) |
| **Offline & Caching** | Local SQLite WAL + CRDT `events/*.ndjson` | Local SQLite WAL + CRDT `events/*.ndjson` | IndexedDB outbox + `sw.js` build-hash precache | Local SQLite WAL + WorkManager background hub sync | Local SQLite WAL + `BGProcessingTask` hub sync |

### 3.2 Safe-Area, Notch/Cutout & Virtual Keyboard Invariants

1. **Non-double-shrink keyboard rule:**
   - **iOS & Android:** If the host window/surface has already shrunk by `delta_h` when the software keyboard animates in, `KeyboardInset.height_pt` reports `max(0.0, raw_kb_bottom_overlap - delta_h)` (and when `delta_h >= safe_area.bottom`, the host reports `safe_area.bottom = 0` so `safe_area.bottom.max(keyboard.height_pt)` never leaves an extra bottom-bar gap above the keyboard). Native shells disable outer scroll-view auto-panning (`UIScrollView` scroll-into-view / `adjustPan`) so the `wgpu` canvas remains pinned at `(0, 0)` and `egui` handles inner scroll via `ScrollArea` and `egui::Ui::scroll_to_rect` / `Response::scroll_to_me`.
   - **PWA (`wasm32`):** `<meta name="viewport" content="width=device-width, initial-scale=1, viewport-fit=cover">` pairs with `height: 100dvh` (`crates/mudroom-ui/pwa/index.html:5,31`), `visualViewport` delta detection, and `env(safe-area-inset-*)` passed into `SafeAreaInsets` via JS-to-WASM interop.
2. **Full-bleed background paint ("zero gesture-bar chin"):**
   - The `wgpu` swapchain / `CentralPanel` backdrop (`pal.bg` from `MudroomPalette`) always fills the full physical screen rect (`0..width, 0..height`), including behind translucent status bars, notches, and bottom home/gesture bars.
   - In PWA mode, toggling Dark/Light theme updates `<meta id="theme-color-meta" name="theme-color">` and `document.documentElement.style.background` **on the same frame** (`0 ms`), preventing white/black strips behind OS gesture bars.
   - Interactive controls are strictly constrained inside `safe_rect` computed by shrinking `screen_rect` by `(top: safe_area.top, bottom: safe_area.bottom.max(keyboard.height_pt), left: safe_area.left, right: safe_area.right)`.

### 3.3 Native File Pickers, Shares & Security-Scoped Access

- Define a non-blocking, event-driven `PlatformFileBridge` trait in `mudroom-ui` (mirroring `TransportUiBackend` so the `egui` render thread never blocks on OS dialogs or browser `Promise`s):
  - `request_pick_source_directory(&mut self, req_id: u64) -> Result<(), String>`
  - `request_pick_files(&mut self, req_id: u64, allow_multiple: bool) -> Result<(), String>`
  - `request_share_files(&mut self, req_id: u64, paths: Vec<String>) -> Result<(), String>` (native Share Sheet on iOS/Android; Finder/file-manager reveal on macOS/Linux; browser download / Web Share API on PWA)
  - `poll_platform_events(&mut self) -> Vec<PlatformEvent>` + `set_repaint_callback(...)` (invoking `ctx.request_repaint()` when async pick/share completes).
- **Android SAF & iOS Security-Scoped Bookmarks:** Platform shells persist OS-granted tree URIs (`takePersistableUriPermission` on Android, `bookmarkData` on iOS) inside app-private metadata and expose a `ByteSource`/`ByteSink` adapter to `mudroom-io` without leaking raw `content://` or bookmark internals into `mudroom-core`.
- **Fallback parity:** On platforms/browsers lacking directory pickers (e.g., iOS Safari PWA), the URI text field and remote daemon browser remain 100% functional so no workflow is dead-ended.

### 3.4 Secret Storage & Zero-Leak Hygiene

- **Native targets (Linux, macOS, Android, iOS):** Bearer tokens, hub Postgres passwords, and cloud OAuth refresh tokens reside exclusively in OS-backed secure enclaves (iOS/macOS Keychain, Android Keystore `AES/GCM` + Jetpack DataStore/Tink, Freedesktop Secret Service) or referenced environment variables (`--auth-token-env`, `--pg-password-env`).
- **PWA (`wasm32`):**
  - Served same-origin by `mud ui --web` (local loopback or remote Tailscale/LAN/HTTPS proxy) and authenticates via `POST /api/auth` setting `mudroom_auth=<encoded>; HttpOnly; SameSite=Strict; Path=/api` (`crates/mudroom-cli/src/ui.rs:626`, verified by `crates/mudroom-cli/tests/ui_web.rs:458`; `[planned]` append `; Secure` when served over HTTPS / `X-Forwarded-Proto: https`).
  - Plaintext bearer tokens, `S3`/`GCS`/`Azure`/Postgres secrets MUST NEVER be written to `localStorage`, `sessionStorage`, IndexedDB, URL query strings, or DOM attributes.
- **Redaction boundary:** `DoctorSummary`, `CatalogCheckoutUiStatus`, SSE events, and HTTP error responses pass through `Redactor` (`crates/mudroom-cli/src/ui.rs`) and `scrub_uri_userinfo_password` (`crates/mudroom-ui-core/src/doctor.rs:144`) before entering `UiState`.

### 3.5 Offline Queue & Service Worker Cache-Busting

1. **Native targets (Linux, macOS, Android, iOS):**
   - `CatalogCheckout` (`crates/mudroom-catalog`) already separates online/offline checkout state (`CatalogCheckoutMode::{Online, Offline}`) and appends HLC CRDT events locally (`events/<actor_id>.ndjson`), surfacing `pending_local_events` via `CatalogCheckoutUiStatus::badge_text()`.
   - Transfers queued while a NAS/cloud destination is unreachable remain resumable via `SeenStore` (`SQLite WAL`) with deterministic `blake3` skip checks.
2. **PWA (`wasm32`) Service Worker (`crates/mudroom-ui/pwa/sw.js`):**
   - **Build-hash cache busting (`[planned]`):** Currently `crates/mudroom-ui/pwa/sw.js:1` uses a static `CACHE_NAME = 'mudroom-ui-shell-v2'`. Upgrade `crates/mudroom-ui/pwa/build-wasm.sh` to inject a content hash of `(mudroom_ui.js, mudroom_ui_bg.wasm, index.html)` into the copied `${DIST_DIR}/sw.js` (`mudroom-ui-shell-<sha16>`, keeping tracked `sw.js` clean) so every WASM/UI rebuild atomically rotates the cache on `activate` and deletes superseded buckets.
   - **HTTP freshness headers (`crates/mudroom-cli/src/ui.rs`):** `index.html`, `manifest.webmanifest`, and `sw.js` are served with `Cache-Control: no-cache` (plus `Service-Worker-Allowed: /` on `sw.js`) so browsers detect updates on the first navigation without manual hard-reload.
   - **Strict API bypass & auth wipe:** `sw.js` never intercepts or caches `/api/*`, `/healthz`, or `/events`. On `401` or explicit sign-out, the PWA purges IndexedDB offline caches and clears in-memory `UiState` in `<= 100 ms`.
   - **PWA offline mutation queue:** Offline catalog tag/rating/flag edits in PWA mode write to a principal-scoped IndexedDB outbox tagged with a deterministic `client_op_id`, draining serially on reconnect and pausing cleanly on CAS conflicts (`Needs review`). Irreversible operations (destructive deletes, hub force-overwrite) fail closed offline with an explicit disabled state and reason.

---

## 4. Feature-Parity & Layout-Adaptation Rules (`LayoutClass`)

### 4.1 Per-`LayoutClass` Adaptation Matrix

| Rule / Dimension | `CompactMobile` (`safe_width < 720 pt`) | `CompactLandscape` (`safe_width >= 720, safe_height < 520`) | `Tablet` (`720 <= safe_width < 960, safe_height >= 520`) | `Desktop` (`safe_width >= 960, safe_height >= 520`) |
|---|---|---|---|---|
| **Navigation Chrome** | 1-row compact header + 5-mode switcher (`I/O\|Catalog\|Search\|People\|Edit`, horizontally scrollable/compact) + per-mode sub-bar (`4–5` tabs, `>= 44 pt` height, `columns(N)` equal width or horizontally scrollable short labels on `< 400 pt` phones for 5-tab `I/O`; `[planned]` move sub-bar to bottom thumb zone — currently rendered at top in `crates/mudroom-ui/src/app.rs:121-127`); when `short_height` (`h < 520` or `keyboard.visible`), header scrolls inline | Header scrolls inline with body (`short_height = true`) so form/loupe keeps `>= 65%` fold | Top 5-mode switcher + collapsible side facet drawer | Docked top 5-mode bar + multi-column split workspace (`>= 75%` content height) |
| **Column Density** | 1 column; secondary panels switch via per-mode tabs (`Locations\|Watchers\|Ingest\|Cull\|Repos`, `Browse\|Facets\|Inspect\|Convert`, `Adjust\|Scopes\|Filmstrip\|Variants`) | 1–2 adaptive columns; keyboard-up mode hides non-essential badges | 2 columns (e.g., Facets + Search/Grid; Inspector below or slide-over) | 2–3 columns (`width >= 1000 pt`: 3-col Facets + Grid + Inspector; `Edit`: Left History + Center Loupe + Right 5-card Inspector + Bottom Filmstrip) |
| **Touch Target Floor** | `>= 44 x 44 pt` (`TOUCH_TARGET_MIN_PX`) on **all** interactive controls (both width and height), `>= 8 pt` sibling gap | `>= 44 x 44 pt` (`TOUCH_TARGET_MIN_PX`) on **all** interactive controls, `>= 8 pt` sibling gap | `>= 44 x 44 pt` when `PlatformCapabilities.coarse_pointer`; `>= 28 pt` fine | `>= 28 pt` fine pointer (`>= 30 pt` inputs), `>= 44 x 44 pt` if `coarse_pointer` |
| **Typography & Numerals** | `>= 11 pt` floor; monospace `tabular-nums` for metrics/bytes/rates; `wrap` on paths/hashes | `>= 11 pt` floor; `nowrap` timestamps & status pills | `>= 11 pt` floor; aligned key/value columns | `>= 11 pt` floor; `<= 68 ch` prose measure; `nowrap` timestamps/units |
| **Shared `ContactSheetGrid` & `LoupeDetailView` (`I/O`, `Catalog`, `Edit`)** | `ContactSheetGrid` (`I/O -> Ingest/Cull`, `Catalog`): 2–3 col virtualized grid + `>= 44 pt` quick-tag sheet; `LoupeDetailView` (`I/O -> Cull`, `Catalog`, `Edit`): Top 55% pinned shared `LoupeDetailView` / 2-up `CompareView` + Bottom 45% (`I/O -> Cull`: `P/X/U/1-5/Color` bar; `Catalog`: quick-tag/collection bar; `Edit`: horizontal knob chips + 44 pt scrub track; `short_height`: Loupe collapses cleanly above active control) | Side-by-side 50/50 shared `LoupeDetailView` + active cull/tag strip or scrub slider | 2–4 col shared `ContactSheetGrid` (`I/O`, `Catalog`) or docked EXIF/Tag/Inspector drawer + touch scrubbers + pinch-zoom + 2-up `CompareView` | `ContactSheetGrid` (`I/O -> Ingest`, `I/O -> Cull`, `Catalog` Browser, [`catalog-view.md`](catalog-view.md) §2); `LoupeDetailView` / N-up `CompareView` (`I/O -> Cull`, `Catalog`, `Edit` with 5 collapsible Inspector cards + Speed-Edit HUD + Scopes, [`io-view.md`](io-view.md) §7.2) |
| **Transient Toasts** | **Top-center** below `SafeAreaInsets.top` (never occludes bottom thumb nav or action bar) | **Top-center** compact pill | **Top-end** | **Top-end** (`<= 1` active working toast, morphs in place) |

### 4.2 Single-Line Overflow & Truncation Tiers

Every text surface in `mudroom-ui` obeys four strict truncation tiers:

1. **Never-truncate tier:** Primary CTAs, destructive confirmation targets/URLs, error messages, validation hints, active tab labels, filter chip labels, KPI values + units, and conflict prompts **must wrap or fit naturally**. Never clip these behind `TextWrapMode::Truncate`.
2. **Middle-elide paths/URIs:** Long file paths and `EndpointUri`s preserve the trailing filename/leaf (`.../<dir>/<file.CR3>`) with full text accessible in tooltip/inspector.
3. **Wrap-anywhere identifiers:** `blake3` hashes, dotted config keys, and raw error tokens wrap cleanly within `ui.available_width()` without pushing horizontal scroll (`max_x <= viewport_w`).
4. **Clamp + disclose:** Dense scan rows (`PlanRow`, facet entries, catalog list rows) cap at 1 line on `Desktop`/`Tablet` and `<= 2` lines on `CompactMobile`, with 1-tap disclosure in the Inspector.

### 4.3 `0 ms` Responsiveness, Semantic Honesty & Overlay Rules

- **Immediate `0 ms` local updates:** Theme switching (`dark_mode`), `PathTransform` preview recomputation, `RouteValidation`, `search_dsl` parsing, and `LayoutClass` transitions apply synchronously on the current `egui` frame with zero network wait.
- **Resolving vs. non-resolving optimistic UI:** Resolving actions (dismissing an error, picking/rejecting during cull, confirming a tag) update UI state at `0 ms` with Undo; non-resolving actions (`Plan`, `Start Transfer`, `Sync`, `Convert`) keep the view in place and display explicit in-flight progress (`TransferRunState`, `catalog.busy`) + rollback on error.
- **Semantic palette exclusivity:** All status colors flow strictly through `MudroomPalette` enum matchers (`theme.rs`). Never introduce raw `Color32::from_rgb(...)` inside panel modules.
- **Single-source counts & units:** Every counter (`planned_count`, `total_assets`, `pending_local_events`, `ready_count/total_count`) derives from one `mudroom-ui-core` function. Missing telemetry displays `—` (never fabricated `0`).
- **One active overlay + symmetric close:** `ComboBox`, modals, and drawers consume pointer hits strictly in top-most `egui::Order` (zero click-through to underlying rows) and close symmetrically via 2nd tap, outside tap, or `Escape`.

---

## 5. Anti-Drift & Anti-Regression Enforcement Architecture

Lessons encoded purely in docs drift within weeks. Every failure mode observed in prior Web/mobile UI iterations is mapped below to a **structural, automated guard** in Mudroom.

### 5.1 Failure-Mode to Structural Guard Matrix

| Historical Visual / Platform Failure Mode | Root Cause | Structural Mudroom Prevention | Enforcement Layer |
|---|---|---|---|
| **iOS/Android keyboard double-shrink & outer scroll pan crushing forms** | OS viewport resize + native keyboard inset added twice; outer scroll container panned | Host subtracts already-applied viewport shrink before setting `KeyboardInset` (`bottom_inset = safe_area.bottom.max(keyboard.height_pt)`); outer pan disabled; single `egui::ScrollArea` | Layer 2 (`CompactMobile` `443x511` KB-up + `CompactLandscape` `844x390` tests) + Layer 4 (iOS/Android shell tests) |
| **Unpainted white/black gesture-bar "chin" strip** | Missing `viewport-fit=cover`, `100dvh`, or `theme-color` sync | `CentralPanel` paints full-screen `pal.bg`; PWA syncs `theme-color` in 0 ms on theme change | Layer 2 (full-bleed bg rect check) + Layer 3 (CDP `100dvh` / `scrollHeight <= innerHeight`) |
| **Trapped modal/drawer scroll when keyboard is up** | Nested `overflow: clip` + `auto` or un-sized containers | Single `ScrollArea::vertical().auto_shrink([false, false])` per pane; `short_height` inline flow at `443x511` / `390x420` | Layer 2 (`short_height` scroll reachability check) |
| **Dead bottom padding / double reserve cascade** | Viewport reserve CSS cascaded into child slots | `SafeAreaInsets` & `KeyboardInset` applied once at root frame (`bottom_inset = max(safe_area.bottom, keyboard.height_pt)`) | Layer 2 (content-height ratio `>= 65%` mobile, `>= 75%` desktop) |
| **Click-through under action dropdown / stuck 2nd-tap popover** | Z-index / event-bubbling race and missing toggle close guard | `egui` top-layer pointer consumption + explicit `ActiveOverlay` state machine | Layer 2 (headless pointer event occlusion test) + Layer 3 (CDP click roundtrip) |
| **Bottom toasts occluding thumb bar / action bar** | Bottom-anchored toast placement on mobile | Toasts anchored top-center (`CompactMobile`) / top-end (`Desktop`) clearing `SafeAreaInsets.top` | Layer 2 (`toast_rect` disjoint from bottom nav `rect`) |
| **Ungated `:hover` traps & undersized touch targets** | Desktop `:hover` rules active on touch; `< 44x44 pt` hit targets (`#install-dismiss:hover` in `crates/mudroom-ui/pwa/index.html:150` needs media gating) | `LayoutClass` enforces `w >= 44 && h >= 44 pt` on all interactive controls (`>= 8 pt` gap) in touch classes; PWA `:hover` wrapped in `@media (hover: hover) and (pointer: fine)` | Layer 1 (`doctor.sh` `:hover` media-gate lint) + Layer 2 (touch rect assertions) |
| **Slow theme/settings lag (`1-3 s` wait on server save)** | Blocking UI paint on network RPC | `UiState` + `apply_theme` mutate synchronously at 0 ms; persistence runs async | Layer 1 (`mudroom-ui` zero blocking I/O lint) + Layer 5 (frame-time check) |
| **Line-wrap / shared-prefix truncation / horizontal overflow on `375 pt`** | Missing wrap/nowrap rules and char-cap slicing | Truncation Tiers + adversarial 80-char shared-prefix & 120-char URI fixtures | Layer 2 (headless `galley.elided == false` + `max_x <= safe_rect.max.x + 1.0` across `375`..`2560`) |
| **Badly formatted modals / unbounded pre-table chrome / stretched mobile stacks** | Missing multi-viewport density budgets and foldable/tall tests | `LayoutClass` + `short_height` multi-column adaptation; `>= 65%` mobile / `>= 75%` desktop content height | Layer 2 (Cartesian matrix incl. `443x511`, `851x785`, `1440x900`, `1680x1822`, `2560x1080`) |
| **Fractional-DPR sticky overlap & subpixel seams (`@2.44x`)** | Static sticky top offsets in DOM | Immediate-mode `egui` per-frame layout + pairwise sibling `Rect` non-overlap check at `ppp = 2.44` | Layer 2 (pairwise `egui::Rect::intersects` == false across fractional DPI) |
| **Cold FOUC & warm-reload `content -> empty -> content` flicker** | Multi-wave CSS/JS load + `replaceChildren` wiping DOM on reconnect | Synchronous frame-0 `apply_theme` + `UiState` LKG retention on SSE reconnect | Layer 2 (headless `UiState` LKG invariant) + Layer 3 (CDP canvas frame-strip stability proof) |
| **Count / semantic color / verb drift across surfaces** | Per-panel local helpers and raw hex colors | Single `mudroom-ui-core` count structs + exhaustive `MudroomPalette` enum methods | Layer 1 (`feature-map.toml` + exhaustive `match` + no raw `Color32` in panels) |
| **Fake demo UI drifting from real app** | Separate mock demo codebase | Demos run real `MudroomApp` over `PreviewBackend` or seeded `SqliteCatalogStore` | Layer 1 + Layer 2 (all tests instantiate real `MudroomApp`) |
| **PWA installability errors & stale Service Worker cache** | Missing manifest icons, auth-blocked manifest, stale `CACHE_NAME`, cached `/api/*` | `[planned]` build-hash `CACHE_NAME` in `${DIST_DIR}/sw.js`, `Cache-Control: no-cache` on shell metadata, `/api/*` bypass | Layer 3 (CDP `Page.getInstallabilityErrors == []` + SW freshness + `ui_web.rs`) |
| **Secret exposure in `localStorage` / DOM / HTTP responses** | Client-side plaintext secret storage or unscrubbed API/error payloads | OS Keychain/Keystore; PWA `HttpOnly; SameSite=Strict; Path=/api` cookie; `Redactor` + `scrub_uri_userinfo_password` | Layer 1 (`localStorage` secret ban) + Layer 3 (`ui_web.rs` sentinel redaction tests) |
| **Silent test skips when Chrome/deps missing in CI** | Tests returning `Ok(())` on missing browser binary | `MUDROOM_REQUIRE_CDP=1` fail-closed + negative mutation tests | Layer 3 + `verifiers/test_verifiers.py` |
| **UI-thread stalls & unvirtualized 10k-row lag** | Disk/net I/O on render frame, `.take(N)` over full Vec, unthrottled repaints | Zero I/O on UI thread, `ScrollArea::show_rows`, `PROGRESS_COALESCE_INTERVAL_MS`, `FgGuard` | Layer 1 (static I/O ban) + Layer 5 (frame-budget benchmark) |
| **Unchecked feature/architecture drift & bundle-size growth** | CLI/Core diverging from UI; unbudgeted WASM/asset growth | `specs/feature-map.toml` parity, `doctor.sh --strict`, and monotonic WASM gzip budget | Layer 1 (`doctor.sh`) + Layer 4 (CI bundle-size ratchet) |

### 5.2 Layer 1 — Compile-Time & `specs/feature-map.toml` Parity

1. **Exhaustive enum & mode parity:** All UI panels dispatch via exhaustive `match` on `UiMode`, `LayoutClass`, `TransferRunState`, `LaneStatus`, `EndpointHealthStatus`, `PlanRowAction`, `CatalogFidelityTier`, and `CatalogCheckoutMode` (no catch-all `_ =>` arms on domain enums in `theme.rs` or navigation bars).
2. **`specs/feature-map.toml` forward & reverse coverage:**
   - **Landed today:** `verifiers/doctor.sh --strict` verifies that every `mudroom-cli` subcommand (`io` `{plan, copy, move, watch, preview-remote, status, bench}`, `catalog`, `doctor`, `ui`), every `mudroom-core` / `mudroom-io` / `mudroom-catalog` module, and every UI crate under `crates/mudroom-ui-core/src/` and `crates/mudroom-ui/src/` is registered in `specs/feature-map.toml` with `l1_unit` / `l2_ui` / `l3_e2e` pointers; `doctor.sh:691-767` enforces zero I/O on `mudroom-core`, and `.github/workflows/ci.yml:64-70` checks `crates/mudroom-ui-core/src/{backend,doctor,layout,lib,plan,state}.rs` for zero I/O.
   - **`[planned]` tightening in `verifiers/doctor.sh`:**
     - Extend the zero-I/O check in both `doctor.sh` and `ci.yml` to include `crates/mudroom-ui-core/src/catalog.rs` (all `wasm32`-clean pure modules);
     - Ban raw `Color32::from_rgb`, `Color32::from_rgba_premultiplied`, `Color32::from_rgba_unmultiplied`, and `Color32::from_hex` outside `crates/mudroom-ui/src/theme.rs`;
     - Ban ungated `:hover` rules in `crates/mudroom-ui/pwa/` (`@media (hover: hover) and (pointer: fine)` required) and `localStorage`/`sessionStorage` token writes;
     - Preserve `#![forbid(unsafe_code)]` across all workspace crates (narrowly allow-listing only isolated Android/iOS host-shim entrypoints if added outside `mudroom-ui`).

### 5.3 Layer 2 — Deterministic Headless `egui` Geometry & Theme Invariant Harness

Evolve the existing viewport smoke tests in `crates/mudroom-ui/src/app.rs` (`headless_frame_renders_all_screen_types_without_panic_or_overflow`, `catalog_mode_renders_cleanly_across_desktop_tablet_and_mobile_viewports`) into a dedicated deterministic `ui_geometry_invariants` suite running in `< 5 s` with zero GPU/display server required:

1. **Full Cartesian Test Matrix:**
   - **Modes:** Every `UiMode` (`I/O` [`UiMode::Io`], `Catalog`, `Search`, `People`, `Edit`, `Settings`) x every compact sub-tab x open/closed `Doctor` & `Converter` overlays.
   - **Viewports, Safe Areas & DPI:**
     - `375 x 667 @ 2.0` (`CompactMobile` narrow SE)
     - `390 x 844 @ 3.0` (`CompactMobile` modern phone + `SafeAreaInsets { top: 59, bottom: 34 }`)
     - `443 x 511 @ 2.44` (`CompactMobile` + `short_height = true`, portrait keyboard-up at fractional DPI)
     - `844 x 390 @ 3.0` (`CompactLandscape` phone landscape + side cutouts `left: 59, right: 59`)
     - `719.9 x 800` and `720.0 x 800` (`MOBILE_BREAKPOINT_PX` seam)
     - `768 x 1024 @ 2.0` (`Tablet` portrait) & `851 x 785 @ 2.44` (`Tablet` unfolded foldable)
     - `959.9 x 768` and `960.0 x 768 @ 1.0` (`Tablet` / `Desktop` seam)
     - `1440 x 900 @ 1.0`, `1680 x 1822 @ 2.0`, and `2560 x 1080 @ 1.0` (`Desktop` standard, tall, and ultrawide)
   - **Themes:** Both `dark_mode = true` and `dark_mode = false`.
   - **Adversarial Fixtures (no toy strings):**
     - Two 80-character shared-prefix destinations/filenames differing only in the final 6 characters;
     - 120-character nested URI paths and unspaced dotted configuration keys;
     - 64-hex `blake3` asset IDs, 4-digit badge counts (`1,248`), `0` / `None` / offline / error / active-transfer states.
2. **Programmatic Assertions on `egui::FullOutput` & `WidgetGeometryRegistry`:**
   - **Horizontal & vertical containment:** Every rendered widget rect stays within `[safe_rect.min.x - 0.5, safe_rect.max.x + 1.0]` horizontally, and pinned chrome plus `ScrollArea` clip rects stay within `[safe_rect.min.y - 0.5, safe_rect.max.y + 1.0]` vertically (catching controls hidden behind notches, home indicators, or the virtual keyboard).
   - **Non-overlap:** No two interactive sibling widgets (`Sense::click()` / `Sense::drag()`) intersect (`rect_a.intersect(rect_b).area() == 0.0`), and transient toast rects remain disjoint from bottom navigation rects.
   - **Touch targets & spacing:** Under `CompactMobile` and `CompactLandscape` (or when `PlatformCapabilities.coarse_pointer` is `true`), **every** interactive widget satisfies `rect.width() >= 44.0 && rect.height() >= 44.0` pt (catching narrow text buttons like `"OK"`, `"Go"`, or `"X"` alongside icon buttons) with `>= 8.0` pt gap between adjacent buttons.
   - **Truncation & galley inspection:** Inspect emitted `egui::epaint::TextShape` galleys (`output.shapes`): Never-Truncate controls (`Button`, `Tab`, `ErrorBanner`, `ConfirmTarget`) must report zero clipped/elided glyphs (`!galley.elided` and bounding-box height fits full wrapped text).
   - **Contrast math:** Every `MudroomPalette` foreground/background text pair (`fg/bg`, `fg/surface`, `muted/surface`, `accent/surface`, `ok/surface`, `warn/surface`, `err/surface`) passes WCAG 2.2 AA (`>= 4.5:1`), and interactive control borders/focus strokes use a dedicated `border_strong` / `accent` token passing WCAG 1.4.11 (`>= 3.0:1`), distinct from quiet `1.4:1` decorative card dividers (`crates/mudroom-ui/src/theme.rs:28,43`).
   - **Pointer occlusion, LKG stability & overlay close:** Inject synthetic `egui::Event::PointerButton` into `RawInput` to verify dropdown menu clicks do not trigger underlying cards, 2nd-tap / `Escape` closes active overlays cleanly, and simulated SSE reconnect preserves last-known-good `UiState` without blank frames.

### 5.4 Layer 3 — Live Browser CDP + PWA Installability + Pixel-Diff Gate

Extend `crates/mudroom-cli/tests/ui_web.rs` and a dedicated headless Chromium CDP verifier (`verifiers/<ui_cdp_gate>`):

1. **Fail-closed execution:** Set `MUDROOM_REQUIRE_CDP=1` in CI; when enabled, missing Chromium or WebSocket client dependencies **must fail** (verified via negative mutation tests in `verifiers/test_verifiers.py`, never silent `return` / `exit 0`).
2. **PWA Installability & SW Freshness:**
   - Build real `wasm32` assets via `crates/mudroom-ui/pwa/build-wasm.sh`, launch `mud ui --web`, and query CDP `Page.getInstallabilityErrors` -> must be `[]`.
   - Assert active Service Worker registration (`navigator.serviceWorker.ready`), versioned `CACHE_NAME` in the built `sw.js` matching current build hash, zero `/api/*` or `/events` entries in `caches`, and `Cache-Control: no-cache` on `sw.js`, `index.html`, and `manifest.webmanifest`.
3. **Runtime Health & Full-Bleed Safe Area:**
   - Zero `console.error`, zero `pageerror`, zero HTTP `>= 400` responses across `I/O`, `Catalog`, `Search`, `People`, and `Edit` smoke flows.
   - `document.documentElement.scrollHeight <= window.innerHeight` and `<meta name="theme-color">` matches `pal.bg` (`MudroomPalette`) on Dark/Light toggle (`0 ms` lag).
4. **Screenshot Capture, Frame-Strip & Pixel-Diff Regression:**
   - Capture deterministic PNGs across `(390x844, 443x511, 851x785, 1440x900) x (dark, light)` for visual inspection and bounded pixel-diff comparison against updated baselines on UI PRs; capture timestamped before/after canvas frame strips on dynamic/animation/reconnect flows.

### 5.5 Layer 4 — 5-Platform CI Matrix & Bundle Budgets

Extend `.github/workflows/ci.yml` with explicit per-platform jobs:

| Job | Runner | Targets & Commands | Required Gate |
|---|---|---|---|
| **Linux Native + Geometry + WASM** | `ubuntu-latest` | `x86_64-unknown-linux-gnu`: `REQUIRE_WASM32=1 bash verifiers/doctor.sh --strict`, `cargo clippy --locked --workspace --all-targets -- -D warnings`, `cargo test --locked --workspace`, `cargo check --locked -p mudroom-ui-core -p mudroom-ui --target wasm32-unknown-unknown`, `python3 verifiers/test_verifiers.py` | Blocking on every PR/push |
| **PWA Bundle + Live CDP** | `ubuntu-latest` | `bash crates/mudroom-ui/pwa/build-wasm.sh`, WASM gzip size budget check (`<= 2.5 MiB` compressed initial WASM+JS), `MUDROOM_REQUIRE_CDP=1` Chromium CDP installability & screenshot suite | Blocking on UI/PWA PRs & `main` |
| **macOS Native (Metal)** | `macos-latest` | `cargo check --locked -p mudroom-ui-core -p mudroom-ui --target aarch64-apple-darwin`, `cargo test --locked -p mudroom-ui-core -p mudroom-ui` | Blocking on `main` & UI PRs |
| **Android Compile & Lint** | `ubuntu-latest` | `cargo check --locked -p mudroom-ui --target aarch64-linux-android` (+ Android host-shim & Gradle/Kotlin shell lint once Android host lands) | Blocking on `main` & UI PRs |
| **iOS Compile & XCTest** | `macos-latest` | `cargo check --locked -p mudroom-ui --target aarch64-apple-ios` (+ `xcodebuild` / `swift test` once iOS host lands) | Blocking on `main` & UI PRs |

### 5.6 Layer 5 — 120 Hz / Frame-Budget Guard

1. **Zero UI-thread I/O:** Static check in `verifiers/doctor.sh` forbids `std::fs`, `std::net`, `ureq`, `rusqlite`, `tokio::runtime::Runtime::block_on`, and synchronous `ImageReader::open` inside `crates/mudroom-ui/src/` (all I/O runs on `LocalBackend` worker pools or async `RemoteHttpBackend` tasks).
2. **Scroll virtualization:** Replace fixed `.take(...)` slices in `crates/mudroom-ui/src/app.rs` (`render_plan_panel`: `.take(50)` at `:784`, `.take(100)` at `:851`) and `crates/mudroom-ui/src/catalog_panel.rs` (`render_facets_panel`: `.take(24)` at `:431`, `.take(32)` at `:459,484`; `render_asset_grid`: `.take(200)` at `:550`; `render_converter_drawer`: `.take(100)` at `:957`) with `egui::ScrollArea::show_rows` so `100,000`-item catalogs render in `O(visible_rows)` time (`<= 2 ms` CPU frame build).
3. **Coalesced progress vs. 120 Hz interaction:** `MudroomApp::logic` drains `TransportUiBackend::poll_progress()` bounded by `PROGRESS_COALESCE_INTERVAL_MS` (`33 ms`), while local pointer/keyboard/scrub gestures repaint immediately at monitor refresh rate (`60–120 Hz`).
4. **Foreground preview preemption:** `I/O -> Cull`, `Edit`, and `People` thumbnail/loupe decodes use `libimg_io::SlabPriority::Priority` and `libimg-store`'s `IdleSyncPolicy` / `FgGuard` (paired with `frame_epoch` cancellation in [`io-view.md`](io-view.md) §7.3) so rapid keyboard culling, interactive pan/zoom, and slider scrubbing preempt background proxy indexing (`<= 8.3 ms` p95 UI-thread build time, tested in headless frame-budget benchmarks).

---

## 6. Phased Rollout & Non-Goals

### Rollout Phases

- **`[P0]` Core Contract & Headless Geometry/Theme Harness:**
  - Upgrade `LayoutMode` -> `LayoutClass` + `is_short_height` + `SafeAreaInsets` + `KeyboardInset` + `PlatformCapabilities` + `RegionState` in `crates/mudroom-ui-core/src/layout.rs` and `state.rs`.
  - Virtualize `PlanPreview`, `CatalogFacets`, `CatalogAssetRow` grid, and diagnostics via `ScrollArea::show_rows`.
  - Add `border_strong` (`>= 3.0:1` WCAG 1.4.11) to `MudroomPalette`, land Layer 1 (`doctor.sh` pure-UI-core I/O, raw-`Color32`, `:hover` media-gate, & UI-thread-I/O checks), and land Layer 2 (`ui_geometry_invariants` Cartesian matrix + WCAG contrast + `galley.elided` + `44x44 pt` touch-target checks).
- **`[P1]` PWA Hardening, CDP Gate, & `I/O` / `Search` / `People` / `Edit` Parity:**
  - Add content-hashed `CACHE_NAME` injection to `crates/mudroom-ui/pwa/build-wasm.sh` (rewriting `${DIST_DIR}/sw.js`), `; Secure` HTTPS auth-cookie support, `@media (hover: hover) and (pointer: fine)` gating on `#install-dismiss:hover`, `theme-color` 0 ms sync, and `MUDROOM_REQUIRE_CDP=1` Chromium installability + frame-strip/pixel-diff gate in CI.
  - Wire `UiMode::{Io, Catalog, Search, People, Edit, Settings}` panels against `mudroom-core::search_dsl`, [`catalog-view.md`](catalog-view.md), [`io-view.md`](io-view.md), [`people-search.md`](people-search.md), and [`edit.md`](edit.md).
- **`[P2]` Native Desktop Polish & Android/iOS Host Shells:**
  - Add non-blocking `PlatformFileBridge` + OS Keychain/Keystore/Secret-Service integration across macOS/Linux.
  - Land isolated Android (`GameActivity` shim) and iOS (`winit` / `UIKit` + `staticlib` shim) shells with SAF/`UIDocumentPicker`, `SafeAreaInsets`/`KeyboardInset` normalization, and 5-platform CI matrix in `.github/workflows/ci.yml`.

### Non-Goals

- **No separate per-OS UI rewrites (SwiftUI, Jetpack Compose, or HTML/CSS component duplication):** All UI rendering stays inside `crates/mudroom-ui` (`egui` + `wgpu`) so feature, theme, and geometry invariants hold universally across all 5 targets.
- **No implementation edits in this spec:** Rust code, native Android/iOS host shells, and CI workflow changes land in follow-on `[P0]`–`[P2]` slices after owner review of this spec.
