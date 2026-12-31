---
title: Mudroom Catalog View, Shared ContactSheetGrid, Tag Hierarchy CRUD/DnD, Instant Collections, & Publish
status: review
summary: Catalog View state, shared GPU-virtualized ContactSheetGrid, Tag Hierarchy Explorer CRUD and drag-and-drop matrix, instant search_dsl and Smart Collections, People/LinkSuggestion triage, and Publish from Catalog View.
updated: 2026-12-31
---

# Mudroom `Catalog` View, Shared `ContactSheetGrid`, Tag Hierarchy CRUD/DnD, Instant Collections, & Publish

- **Status:** `review` — Architecture, shared `ContactSheetGrid` contract, `CatalogWorkspaceState`, Tag Hierarchy Explorer CRUD, drag-and-drop safety matrix, instant `search_dsl` + 1-click Smart Collections, People / `LinkSuggestion` triage, and **Publish from `Catalog` View** specification ready for owner review.
- **Companion specs:** [`architecture.md`](architecture.md) (§1.1 strict workflow-agnostic engines vs. bundled views, §2 Step 4 publishing & color management), [`library-and-onboarding.md`](library-and-onboarding.md) (`Library` vs. `Catalog` terminology, zero-config local SQLite onboarding, and `mirror`/`migrate`/`merge`/`split` lifecycle), [`search-and-tags.md`](search-and-tags.md) (typed `TagKey`/`TagValue`, provenance CRDT, `search_dsl`, `SmartPredicate`), [`io-view.md`](io-view.md) (`I/O` View, `ReadThroughMediaCache`, `I/O -> Cull`, & shared `LoupeDetailView` / `CompareView` §7.2), [`people-search.md`](people-search.md) (face regions, clusters, `Auto`/`Human`/`Rejected` provenance), [`ui-platforms.md`](ui-platforms.md) (`UiMode::Catalog`, `LayoutClass`, `ScrollArea::show_rows` virtualization, `MudroomPalette`, `PlatformFileBridge`), [`adapters.md`](adapters.md) (8-format catalog interoperability, `ApplePhotosAdapter`), [`edit.md`](edit.md) (shared loupe, downstream editing, & `MetadataPolicy` / `libimg.dag@v1` boundary).
- **Grounded codebase surfaces:**
  - `crates/mudroom-core/src/search_dsl.rs` (`parse_query`, `ParsedQuery`, `QueryTerm`, `SearchParseError`, `MAX_QUERY_DEPTH`)
  - `crates/mudroom-core/src/schema.rs` (`CloudConfig`: `S3Config`, `GcsConfig`, `AzureConfig`, `GDriveConfig`, `DropboxConfig`, `BoxConfig`, `OneDriveConfig`; `NasConfig`: `SftpConfig`, `SmbConfig`; `OAuth2EnvConfig`)
  - `crates/mudroom-catalog/src/model.rs` (`TagPath`, `TagKey`, `TagKind`, `TagValue`, `TagProvenance`, `RejectReason`, `Collection`, `CollectionId`, `CollectionKind`, `CollectionRole`, `SmartPredicate`, `VariantRef`)
  - `crates/mudroom-catalog/src/crdt.rs` (`CatalogState`, `AssetCrdt`, `CollectionCrdt`, `TypedTagCrdt`, `CatalogOp`, `CatalogEvent`, `HlcTimestamp`)
  - `crates/mudroom-catalog/src/apple_photos.rs` (`ApplePhotosAdapter`, `ApplePhotosManifest`, `ApplePhotosManifestAlbum`, `ApplePhotosManifestAsset`)
  - `crates/mudroom-catalog/src/store.rs` (`SqliteCatalogStore`, `TransportCatalogStore`, `CatalogCheckout`, `CatalogSearchQuery`)
  - `crates/mudroom-ui-core/src/catalog.rs` (`CatalogUiState`, `CatalogAssetRow`, `CatalogFacets`, `CatalogFacetEntry`, `CatalogCheckoutUiStatus`)
  - `crates/mudroom-ui/src/catalog_panel.rs`, `crates/mudroom-ui/src/app.rs`, `crates/mudroom-ui/src/theme.rs`
  - `crates/mudroom-cli/src/catalog.rs` (`mud catalog`), `crates/mudroom-cli/src/io.rs` (`mud io`), & `crates/mudroom-cli/src/ui.rs` (`/api/catalog/*`)

---

## 1. Purpose, Core Invariants & Grounded Baseline

The **`Catalog` View** (`UiMode::Catalog`) is Mudroom's high-speed library browser, taxonomy manager, and collection organizer. Consistent with [`library-and-onboarding.md`](library-and-onboarding.md), **`Catalog`** refers specifically to the hierarchical tags and collections that are many-to-many with photos (unlike Lightroom, which mashes `Library` and `Catalog` together), while **`Library`** denotes the complete unified persistent state (`I/O` + `Catalog` + `Edit`). Photographers use `Catalog` to browse `100,000+` assets at GPU refresh rates, build and reorganize deep tag hierarchies with full CRUD and natural drag-and-drop, filter instantaneously via the unified Query DSL, turn any search or tag filter into a live Smart Collection in one click, curate static Albums / Collection Sets, and triage People clusters and incoming cross-ingest link suggestions.

Four foundational invariants govern this design:

1. **Strict Catalog vs. View Separation (`mudroom-catalog` stays workflow-agnostic):**
   - Consistent with [`architecture.md`](architecture.md) §1.1 and [`search-and-tags.md`](search-and-tags.md) §1.1, `mudroom-catalog` stores **only** assets, locations, variants/edits, raw typed key-value tags (`TagKey`/`TagValue`), hierarchical `TagPath`s, `Collection`s (`Static`, `Smart`, `Container`), `FaceRegion`s, and HLC/CRDT provenance (`Human`, `Auto`, `Rejected`).
   - `mudroom-catalog` **MUST NOT** store UI pane layouts, drag-and-drop gestures, hotkey bindings, card badge layouts, or hardcoded workflow buckets (`Inbox`, `Previous Import`).
   - **`mudroom-ui` (`mud ui`)** is the bundled default set of Views (`I/O`, `Catalog`, `Search`, `People`, `Edit`, `Settings`, `Doctor`) and owns workspace layout, drag-and-drop rules, selection state, View-declared tag badges on grid cards, and lazy preview resolution policy.
2. **Two Shared Canvas Components — Zero Duplicate Grids or Loupes:**
   - **Shared `ContactSheetGrid` (§2):** One GPU-virtualized multi-image grid component (`mudroom-ui-core` state + `mudroom-ui` renderer) shared identically by **`I/O -> Ingest`**, **`I/O -> Cull`**, and **`Catalog`** (as well as `Search` and `People` asset views).
   - **Shared `LoupeDetailView` / `CompareView` ([`io-view.md`](io-view.md) §7.2):** One GPU single-image / detail / N-up comparison component shared identically across **`I/O -> Cull`**, **`Catalog`** (when punching into an asset from the browser), and **`Edit`**. Separate or forked grid/loupe implementations in any view are forbidden.
3. **Instantaneous `0 ms` UI Interactions & `< 1 ms` Embedded Preview Decode:**
   - Thumbnail grids extract embedded camera JPEGs via `libimg-raw` (`extract_raw_preview`) and decode at target tile size with `libimg-codec` DCT shrink-on-load (`decode_jpeg_scaled`), backed by `egui::ScrollArea::show_rows` (`O(visible_rows)` CPU build, `<= 2 ms` on `100,000+` assets) and `ReadThroughMediaCache` ([`io-view.md`](io-view.md) §4).
   - Search DSL parsing (`mudroom_core::search_dsl::parse_query`), tag-tree filtering, selection/range arithmetic, and optimistic tag/collection writes update UI state synchronously (`0 ms` with Undo) while background `LocalBackend` / `RemoteHttpBackend` tasks commit atomic CRDT batches (`CatalogEvent`).
4. **Zero Drag-Only Traps:**
   - Every drag-and-drop gesture in the matrix (§5) has a first-class keyboard, context-menu, and `>= 44x44 pt` mobile/touch equivalent (`CompactMobile`, `CompactLandscape`).

### 1.1 Grounded Reality: Implemented Today vs. Proposed Here

| Capability | Current Status | Grounded Reality & Gap Closed by This Spec |
| :--- | :--- | :--- |
| Typed tags (`TagKey`, `TagValue`, `TagPath`, `TypedTagCrdt`), `SmartPredicate`, `CollectionKind::{Static, Smart, Container}`, `CollectionRole` | **Implemented** in `mudroom-catalog` | `crates/mudroom-catalog/src/model.rs` & `crdt.rs` already support `A\|B\|C` hierarchies, typed namespaces, split `auto_reg`/`human_reg` provenance, `SmartPredicate` evaluation parity, and fractional `order_key` static collections. **Gap:** no standalone CRDT register for unassigned/empty vocabulary nodes (`TagVocab`) and no single atomic subtree-rewrite CRDT op. |
| Zero-I/O `search_dsl` (`parse_query`, `ParsedQuery`, `SearchParseError`) & `SmartPredicate` compilation | **Implemented** in `mudroom-core` & `mudroom-catalog` | `crates/mudroom-core/src/search_dsl.rs` parses queries into `ParsedQuery` identically on native and `wasm32`; `mudroom-catalog` compiles `ParsedQuery` into `SmartPredicate`. **Gap:** `catalog_panel.rs` does not yet surface inline syntax errors, live autocomplete chips, or 1-click "Save Filter as Smart Collection". |
| Checkout status, 3-way facets, text asset list, Asset Inspector, & 8-format converter | **Implemented** in `mudroom-ui` & `mudroom-ui-core` | `crates/mudroom-ui/src/catalog_panel.rs` currently renders text-only rows capped at `.take(200)` (`facets` at `.take(24)` / `.take(32)`), single-asset selection only, and flat tag strings with no tag CRUD or DnD. |
| Shared GPU-virtualized `ContactSheetGrid`, Tag Hierarchy Explorer CRUD/DnD, 1-click Smart Collections, & People / `LinkSuggestion` triage | **Implemented** | Shared `ContactSheetGrid`, `LoupeDetailView` / `CompareView` (with synced zoom/pan + `Keep A`/`Keep B`/`Keep Both` EditRecipe conflict triage + batch stepping), Tag Explorer CRUD + DnD, 1-click Smart Collection creation, People cluster triage, and `LinkSuggestion` review are implemented in `web/`. |
| Synced `WorkspaceDoc` Views & Presets (`Saved Views`, export presets) + Multi-path `LocationDef` availability & alias rebind | **Implemented** | Schema-opaque `WorkspaceDoc` (`<= 256 KiB`, secret-free LWW CRDT per `(namespace, doc_id)`) persists `Saved Views` & `Edit` export presets across devices via `/api/workspace/docs*`; Inspector surfaces `Original Known (N)` vs local `Reachable`/`Offline` status and `I/O -> Locations` supports local mount-alias rebind via `/api/library/locations/alias`. |
| **Publish from `Catalog` View** (arbitrary groups -> Filesystem/NAS, `gdrive`/Cloud, `Google Photos`, `Apple Photos`, `Flickr`, extensible adapters) | **Partial / Proposed** (`[P1]`–`[P2]`) | **Implemented primitives:** `CloudConfig` (`s3`/`r2`, `gs`, `az`, `gdrive`, `dropbox`, `box`, `onedrive`), `NasConfig` (`sftp`, `smb`), `mudroom-io` WAL (`SeenStore`), & `ApplePhotosAdapter` (`apple_photos_manifest.json`). **Gap:** `Catalog` View `Publish...` sheet (`PublishScope` over selection/collection/tag/`search_dsl`), `libimg` render preset graph, `Google Photos` / `Apple Photos` PhotoKit / `Flickr` / extensible `PublishTargetAdapter`s, `PublishOffline` preflight, and raw `PublishRecord` incremental sync. |

---

## 2. Two Shared Canvas Components (`ContactSheetGrid` + `LoupeDetailView`)

To guarantee identical rendering, keyboard/mouse feel, and `120 Hz` responsiveness across **`I/O -> Ingest`**, **`I/O -> Cull`**, **`Catalog`**, and **`Edit`**, Mudroom's unified TS/Web UI (`web/`, backed by pure view-model types in `mudroom-ui-core` and `/api/media/*` + `/api/catalog/*` in `mud ui --web`) factors its media canvases into **exactly two** reusable components:

| Component | Consumers | Role & Boundary |
| :--- | :--- | :--- |
| **`ContactSheetGrid`** *(defined here)* | **`I/O -> Ingest`** (queued/staged sources), **`I/O -> Cull`** (contact sheet `G`), **`Catalog`** (library browser + collection ordering), `Search`, `People` photo view | Virtualized GPU thumbnail grid (`ScrollArea::show_rows`), `< 1 ms` `libimg` preview ladder, multi-select (`Click`, `Shift+Click`, `Cmd/Ctrl+Click`, marquee), drag-source, View-declared badge slots, optional manual reorder drop-slots (static collections). |
| **`LoupeDetailView` / `CompareView`** *([`io-view.md`](io-view.md) §7.2)* | **`I/O -> Cull`** (`Space`/`Enter`/`C`), **`Catalog`** (`Space`/`Enter`/`C` inspect/compare), **`Edit`** (`E` / `LoupeHostMode::Edit`) | Shared `fit` / `1:1` / `2:1` GPU canvas, synchronized `2..=4`-up `CompareView`, `frame_epoch`-canceled lazy resolution (`EmbeddedPreview` -> `SmartProxy` -> `FullOriginal`), EXIF/Histogram/Clipping/Face overlays. |

### 2.1 Shared `ContactSheetGrid` Contract (`mudroom-ui-core` + `mudroom-ui`)

```rust
pub enum ContactSheetHostMode {
    /// I/O -> Ingest: displays source/staged entries (hashed or pre-hash IndexedFileRecord),
    /// route destination badge, and dedup status; drag-to-remove/include.
    IoIngest,
    /// I/O -> Cull: displays Filter Request queue items; View-owned P/X/U/0-5/color hotkeys
    /// with optional auto-advance and unhashed staged cull badges.
    IoCull,
    /// Catalog Browser: displays CatalogAssetRow hits + collection order; full drag-source
    /// onto Tag Explorer / Collections, optional fractional reorder inside Static collections.
    Catalog {
        allow_manual_reorder: bool, // True only when viewing a CollectionKind::Static album
    },
}

pub enum GridThumbSize {
    Small,   // ~112 pt tile width
    Medium,  // ~168 pt tile width (default Desktop)
    Large,   // ~240 pt tile width
    XLarge,  // ~340 pt tile width
    Custom(f32),
}

pub struct TagBadgeSlot {
    pub key: TagKey,             // View-declared KV tag (e.g. "cull|rating", "cull|flag", "cull|label")
    pub label_override: Option<String>,
}

pub struct ContactSheetSelection {
    pub active_id: Option<String>,      // Primary focused item (AssetId or pre-hash key)
    pub anchor_id: Option<String>,      // Shift+Click range anchor
    pub selected_ids: BTreeSet<String>, // Ordered/deterministic multi-selection set
}

pub struct ContactSheetState {
    pub host_mode: ContactSheetHostMode,
    pub thumb_size: GridThumbSize,
    pub selection: ContactSheetSelection,
    pub badge_slots: Vec<TagBadgeSlot>, // View-owned: catalog stores raw KV only
    pub show_filenames: bool,
    pub show_replica_dot: bool,         // Online/Offline/Cached residency dot
    pub scroll_to_active_pending: bool, // Syncs scroll row on Loupe -> Grid return
}
```

### 2.2 Performance, Selection & Decode Invariants

1. **Zero-Copy Virtualized Grid (`O(visible_rows)`):**
   - `ContactSheetGrid` computes `cols = ((available_width + gap) / (tile_w + gap)).floor().max(1)` deterministically per frame and passes `total_rows = items.len().div_ceil(cols)` to `egui::ScrollArea::vertical().show_rows(ui, row_height, total_rows, ...)`.
   - For `100,000` assets, only the `~3–6` visible viewport rows (plus `±2` rows prefetch window) allocate UI widgets or issue preview lookups (`<= 2 ms` CPU frame build; strictly eliminates `.take(200)` caps in `crates/mudroom-ui/src/catalog_panel.rs`).
2. **`< 1 ms` Embedded Preview & `SlabPriority::Priority` Preemption:**
   - Visible tiles request `PreviewTier::EmbeddedPreview` / `SmartProxy512` from `ReadThroughMediaCache` ([`io-view.md`](io-view.md) §4) at `libimg_io::SlabPriority::Priority` with an active `libimg_store::FgGuard`.
   - Native decoding extracts the embedded camera JPEG via `libimg-raw` (`extract_raw_preview`) and scales on DCT blocks via `libimg-codec` (`decode_jpeg_scaled` at `Quarter` / `Eighth` scale) with zero full-frame intermediate buffer.
   - Rapid scrolling increments a `scroll_epoch` watermark; queued off-screen decode requests whose rows scrolled out of the `[visible_first - 2*cols .. visible_last + 2*cols]` window abort before decode (`0` wasted CPU/GPU texture uploads).
   - Remote PWA (`RemoteHttpBackend`) fetches bounded JPEG/WebP tiles via `GET /api/io/preview?asset_id=...&tier=512` (or `tier=embedded`) into an LRU GPU texture atlas capped by the `ReadThroughMediaCache` budget ceiling (`ReadThroughCacheStatus`).
3. **Uniform Multi-Select & Keyboard/Mouse Ergonomics:**
   - **Single click:** Selects item (`selected_ids = {id}`), sets `active_id = anchor_id = Some(id)`.
   - **`Shift+Click` (or `Shift+Arrow`):** Contiguous inclusive range `[anchor .. clicked]` in current grid sort order.
   - **`Cmd/Ctrl+Click`:** Toggles `id` in `selected_ids` and updates `active_id`.
   - **`Cmd/Ctrl+A`:** Selects all items in current result set (bounded lazily by index slice, not cloning `100k` textures).
   - **Marquee drag on gutter/background:** Rubber-band rectangle selects all intersecting tiles (`Shift+Drag` unions, `Cmd/Ctrl+Drag` toggles).
   - **Drag-source initiation:** Dragging *on* any selected tile initiates a multi-item drag payload `DragPayload::Assets(Vec<AssetDragRef>)` carrying all `selected_ids` (or the single dragged tile if it was unselected), showing a stacked thumbnail ghost with a crisp count badge (`"12 photos"`).
4. **Seamless `ContactSheetGrid` ↔ Shared `LoupeDetailView` / `CompareView` ↔ `Edit`:**
   - Pressing `Space` / `Enter` or double-clicking any tile in `Catalog` opens the exact shared `LoupeDetailView` ([`io-view.md`](io-view.md) §7.2) in `LoupeHostMode::Catalog` (preserving `ContactSheetSelection` and synchronizing `active_id` on `←`/`→` step so returning via `G` / `Esc` scrolls cleanly to the active frame).
   - Pressing `C` with `2..=4` selected tiles opens the shared `CompareView` (`sync_pan_zoom = true`); pressing `E` hands off the active selection + `LoupeViewportState` directly to `UiMode::Edit` (`LoupeHostMode::Edit`).
   - Lazy resolution escalation (`EmbeddedPreview` -> `SmartProxy2048` -> `FullOriginal` on `dwell_escalate_ms = 120 ms` or `1:1` punch-in) and `CacheMissOffline` honesty pills behave identically across `I/O -> Cull`, `Catalog`, and `Edit`.

---

## 3. `Catalog` View Workspace State & Layout (`UiMode::Catalog`)

### 3.1 Pure `CatalogWorkspaceState` (`mudroom-ui-core`)

Extending `CatalogUiState` (`crates/mudroom-ui-core/src/catalog.rs`) while keeping pure state `wasm32`-clean and zero-I/O:

```text
CatalogWorkspaceState
├── checkout_status: Option<CatalogCheckoutUiStatus> // Online/Offline, pending events, repo sync shortcut
├── search: CatalogSearchBarState                    // DSL text, parsed AST/errors, active filter chips, autocomplete
├── tag_tree: TagExplorerState                       // Hierarchical TagTreeNode cache, expanded paths, counts, edit draft
├── collections: CollectionTreeState                 // Container Sets/Projects, Static Albums, Smart Collections, target_id
├── locations_facet: Vec<CatalogFacetEntry>          // Virtualized Location filter facet (ScrollArea::show_rows)
├── surface_mode: CatalogSurfaceMode                 // Grid | Loupe | Compare | PeopleClusters | LinkSuggestions
├── grid: ContactSheetState                          // Shared ContactSheetGrid state (HostMode::Catalog)
├── loupe: LoupeViewportState                        // Shared LoupeDetailView / CompareView state
├── pending_links: Vec<LinkSuggestionRow>            // [planned] Ambiguous cross-ingest / late-original proposals
├── inspector: AssetInspectorState                   // Selected asset(s) batch metadata, typed tags, locations, variants
├── publish_sheet: Option<PublishSheetState>         // Non-blocking Publish from Catalog View sheet (scope, preset, target, diff)
├── dnd: CatalogDragState                            // Active DragPayload + hovered DropTarget + validity/reason
└── converter_open: bool                             // Collapsible 8-format Star-Topology Converter drawer
```

### 3.2 Layout Adaptation Across `LayoutClass` ([`ui-platforms.md`](ui-platforms.md) §4)

| Surface / Zone | `Desktop` (`>= 960 pt`) | `Tablet` (`720..960 pt`) | `CompactMobile` (`< 720 pt`) / `CompactLandscape` |
| :--- | :--- | :--- | :--- |
| **Top Bar** | Checkout/Multi-Repo pill + Search DSL bar (`mudroom_core::search_dsl`) + 1-click **`+ Smart Collection`** & **`Publish...`** (`Cmd/Ctrl+Shift+P`) CTAs + `Grid \| Loupe \| People \| Links (N) \| Converter` switcher | Same compact bar; `Publish...`, `Converter`, & `Links` open as modal sheet | Compact Search DSL bar + `+ Smart` / `Publish` actions + `>= 44 pt` sub-bar (`Browse \| Tags & Cols \| Inspect \| More`) |
| **Left Pane** | Collapsible **Explorer Sidebar** (`ScrollArea::show_rows` throughout): **Collections** (`Smart`, `Static`, `Sets`), **Tag Hierarchy Explorer** (CRUD + DnD), **Locations** facet | Slide-over / left split column (`Collections` + `Tag Hierarchy Explorer`) | Dedicated **`Tags & Cols`** mobile tab (`>= 44x44 pt` rows, inline `+`, `Rename`, `Move to...`, `Save Smart Collection` sheet) |
| **Center Canvas** | Shared **`ContactSheetGrid`** (or shared `LoupeDetailView` / `CompareView` + bottom filmstrip) with View-declared tag badges & `S/M/L/XL` zoom slider | Shared `ContactSheetGrid` / `LoupeDetailView` | Full-width 2–3 column `ContactSheetGrid` (or 55% top `LoupeDetailView` + bottom quick-tag bar) |
| **Right Pane** | Collapsible **Multi-Asset Inspector**: shared metadata batch edit, `Human`/`Auto`/`Rejected` typed-tag chips, `FaceRegion` list, physical replicas (`Online`/`Offline`), variants | Below canvas or slide-over drawer | Dedicated **`Inspect`** mobile tab |

---

## 4. Tag Hierarchy Explorer Pane (Full CRUD & Rollup Counts)

The **Tag Hierarchy Explorer** presents every hierarchical and typed tag in one fast, keyboard- and mouse-navigable tree grouped cleanly by namespace (`search-and-tags.md` §2.1):

1. **Namespaces & Display Grouping:**
   - **Keywords (`kw`, default):** Hierarchical `A|B|C` tree (`TagPath`, synced bidirectionally with `lr:hierarchicalSubject`, `digiKam:TagsList`, and `dc:subject`).
   - **People (`person`):** Named people (`person|Alice`) and unnamed clusters (`person|cluster:c_019a`), linked seamlessly with [`people-search.md`](people-search.md).
   - **Places (`geo`):** Reverse-geocoded / IPTC hierarchy (`geo|country`, `geo|city`, `geo|place`).
   - **Workflow / Typed (`cull`, `ingest`, `semantic`, `exif`, `<custom>`):** Collapsible namespace branches showing raw typed KV keys (`cull|flag`, `cull|rating`, `cull|label`, `ingest|batch`, `semantic|scene|*`, user-defined `ns|key`) with distinct type/provenance icons — keeping `mudroom-catalog` strictly schema-free for view layouts.
2. **Count Rollup & Provenance Badges:**
   - Each tree node `N` displays:
     - **Deduplicated Subtree Count (`subtree_count`):** Exact count of distinct active assets carrying `N` *or any descendant* `N|*` (an asset carrying both `Place|Japan` and `Place|Japan|Kyoto` increments `Place|Japan`'s rollup count by **1**, not 2), plus optional `direct_count` on hover/detail.
     - **Pending Auto-Tag Badge (`auto_pending_count`):** When `TagProvenance::Auto` assertions exist under `N` (from background passes), an amber pill (`14 auto`) enables 1-click **"Review Auto-Tags"** (`source:auto tag:N|*`).
3. **Full Tag & Hierarchy CRUD Operations:**

| Action | Trigger (Desktop / Mobile) | Semantics, CRDT Persistence & Edge Cases |
| :--- | :--- | :--- |
| **Create Tag / Child Tag** | `+` header button, `Right-click -> New Child Tag`, or `Cmd/Ctrl+Shift+T` | Validates segment rules (`TagPath::parse` / `TagKey::new`: non-empty, no control chars, `<= 512` bytes, `\|` cannot appear inside a single segment name, and `TagKey::new` bounds `namespace` to `1..=64` ASCII `[a-z0-9_-]`). Creates node in `CatalogState` (and optionally applies to current selection if `"Tag N selected photos"` is checked). |
| **Vocab Persistence *(Proposed `[P1]`)*** | Creating an empty/unused category tag before tagging assets | Today `CatalogState` derives tags solely from `AssetCrdt.tags` / `typed_tags`. `[P1]` adds an optional `TagVocabCrdt` map (`CatalogOp::UpsertTagVocab` / `RemoveTagVocab` with `exportable: bool`, `synonyms: Vec<String>`) so curated empty hierarchies persist across `.mudroom.cat.json` checkouts and multi-repo sync without polluting assets. (Prior to `[P1]`, empty draft nodes live in local UI state until first asset assignment.) |
| **Rename Node** | `F2`, slow double-click, or `Context -> Rename` | Renaming `Place\|Japan` -> `Place\|Nippon` updates `Place\|Japan` and all descendant paths `Place\|Japan\|*` across every matching asset in one atomic `BatchId` transaction (`Undo` reverts cleanly). Preserves `Human`/`Auto`/`Rejected` provenance per asset and checks sibling name collisions (§5.2). |
| **Re-parent Subtree** | Drag-and-drop (§5) or `Context -> Move to Parent...` | Moves `A\|B` (+ all descendants `A\|B\|*`) under `X\|Y` -> `X\|Y\|B\|*` (or root `B\|*`). Rejects cycles & cross-namespace invalid drops; handles collisions explicitly (§5.2). |
| **Merge Tags** | `Context -> Merge into...` or collision modal | Merges `SourcePath` (and optional subtree) into `TargetPath` (`CatalogOp::AddTag`/`RemoveTag` or atomic batch), deduplicating assets already tagged with `TargetPath` and preserving `Human` > `Auto` precedence. |
| **Delete Node / Subtree** | `Delete` / `Backspace` or `Context -> Delete` | Always shows a concise confirmation modal with exact impact (`"Remove 'Place\|Japan' and 3 child tags from 142 photos?"`), offering **(a) Delete tag & subtree** vs. **(b) Delete node only (promote children to parent)** when children exist. For `TagProvenance::Auto` assertions, emits `RejectReason::DismissedAutoTag` tombstones so background passes never resurrect deleted auto-tags. |
| **Quick-Apply / Filter** | Click row = filter grid (`tag:Path\|*`); Checkbox / `T` / DnD = toggle tag on selection | Clicking a tag filters `ContactSheetGrid` immediately (updating Search DSL bar chips); `Shift+Click` adds/ORs or `Alt+Click` negates (`-tag:Path\|*`). |

---

## 5. Sensible Drag-and-Drop Matrix & Safety Invariants

### 5.1 Complete Drag-and-Drop Interaction Matrix

| # | Drag Source | Drop Target | Resulting Operation & Visual Feedback |
| :--- | :--- | :--- | :--- |
| **1** | **Photo(s)** (`1` or `K` selected from `ContactSheetGrid`) | **Tag node** (`TagPath` or `person\|*` in Tag Explorer) | Applies the target tag to all `K` assets (`Human` provenance) in one undoable `BatchId` (`"Tag 12 photos with 'Kyoto'"`). Dropping onto `person\|Alice` assigns/confirms `person\|Alice`. |
| **2** | **Photo(s)** (`1` or `K` selected from `ContactSheetGrid`) | **Static `Collection`** (`CollectionKind::Static`) | Appends `(asset_id, master_or_active_variant_id)` via `CatalogOp::AddCollectionItem` with monotonic `order_key` (`"Add 12 photos to 'Portfolio 2026'"`). Already-present items are skipped without duplicating. |
| **3** | **Photo(s)** (`1` or `K` selected) | **Collections Header / `Container` Set / `"+ Drop here for New Collection"` zone** | Opens inline-named **New Static Collection** (under the target `Container` set if dropped on one) pre-populated with the `K` dropped assets. |
| **4** | **Tag node** (or multiple selected tags) | **Photo tile** or **active `ContactSheetGrid` selection** | If dropped onto a selected photo, tags all `K` selected photos; if dropped onto an unselected photo, tags that photo (`"Apply 'Street' to 1 photo"` / `"Apply 'Street' to 12 selected photos"`). |
| **5** | **Tag node / Subtree** (`A\|B`) | **Another Tag node (`X\|Y`)** or **Keywords Root drop rail** | Re-parents subtree `A\|B\|...` -> `X\|Y\|B\|...` (or root `B\|...`). Live drop indicator shows `"Move 'B' (+3 children, 84 photos) under 'X\|Y'"` or explicit red invalid tooltip on forbidden drops (§5.2). |
| **6** | **Tag node**, **Search DSL bar drag handle**, or **active filter chip(s)** | **Collections pane** (root, `Container` set, or `"+ Drop to Save Smart Collection"` zone) | **1-click Smart Collection creation:** compiles the dropped tag (`tag:A\|B\|*`), multi-tag selection (`And(...)`), or active `Search` AST into `Collection { kind: CollectionKind::Smart { query: SmartPredicate }, role: CollectionRole::SmartAlbum }` with inline title prompt. |
| **7** | **Collection** (`Static`, `Smart`, or `Container`) | **Collection Set (`Container`)** or **between sibling collections** | Re-parents (`parent_id`) or reorders (`sort_order`) via `CatalogOp::UpsertCollection`, rejecting container self/descendant cycles. |
| **8** | **Photo(s)** inside a **Static `Collection`** | **Insertion gap between tiles** inside `ContactSheetGrid` | Reorders items by computing midpoint fractional `f64` `order_key` via `CatalogOp::AddCollectionItem` (with automatic sibling renormalization when `f64` midpoint precision saturates, i.e. `mid == prev \|\| mid == next`; only active when `allow_manual_reorder == true`). |
| **9** | **Photo(s)** | **`Smart` Collection** (`CollectionKind::Smart`) | **Explicitly invalid drop:** shows a clear muted tooltip `"Smart Collections update automatically from their filter query — tag photos or edit the query instead"` (zero silent failure). |
| **10** | **Photo(s)** (`1` or `K` selected), **Collection**, or **Tag node** | **Pinned `Publish Target` slot** (`DropTarget::PublishTarget` in Explorer sidebar) | Opens the non-blocking **Publish Sheet** (§8) pre-bound to that target and `PublishScope` (`Selection`, `Collection`, or `TagFilter`) with live incremental diff. |

### 5.2 Must-Handle Drag-and-Drop Edge Cases & CRDT Safety

1. **Cycle & Self-Drop Rejection (`TagHierarchyError::CycleDetected`):**
   - Dropping tag `T` onto `T` itself or any descendant `D` where `D.is_in_subtree(T)` (`crates/mudroom-catalog/src/model.rs:518`) MUST be rejected at drag-hover time (invalid cursor + red border + inline tooltip **`"Cannot drop tag onto itself or its descendant"`**) AND enforced defensively in `mudroom-ui-core` / `mudroom-catalog` command execution.
   - Identical cycle rejection applies when dragging a `CollectionKind::Container` set onto itself or any nested descendant collection set.
2. **Explicit Name Collision Resolution:**
   - When re-parenting `SourceParent|Leaf` under `TargetParent` where `TargetParent|Leaf` already exists (or renaming `A|Foo` -> `A|Bar` when `A|Bar` exists), Mudroom MUST NOT silently merge or overwrite. It opens a 3-choice modal:
     - **Merge Subtrees:** Combines `SourceParent|Leaf` (+ descendants recursively) into `TargetParent|Leaf`, preserving `Human` > `Auto` provenance and deduplicating assets.
     - **Rename Moved Node:** Inserts as `TargetParent|Leaf (2)` (or user-edited segment).
     - **Cancel:** Aborts with zero mutations.
3. **Namespace Boundary Guard:**
   - Free subtree re-parenting applies strictly within `kw|*` (`Keywords`).
   - Dragging system/read-only metadata nodes (`exif|*`, `time|*`, `ingest|*`, `pass|*`, `region|*`, `sys|*`) onto another tag node is rejected cleanly (`"Metadata tags in namespace 'exif' cannot be re-parented"`), though dragging them onto the **Collections pane** (Row 6) works seamlessly to create a Smart Collection (e.g., `exif.camera:"Z 9"` -> Smart Collection)!
   - Dragging `person|Cluster` onto `person|Alice` routes through [`people-search.md`](people-search.md) cluster naming/merge rather than string path concatenation.
4. **Atomic CRDT Provenance & Smart Collection Consistency:**
   - Every multi-asset tag rename, re-parent, or merge executes as one `BatchId` atomic CRDT commit (`events/<actor_id>.ndjson` + SQLite `BEGIN IMMEDIATE` transaction), preserving `Human` vs `Auto` vs `Rejected` registers per asset and marking affected `.xmp` sidecars dirty for export.
   - **Smart Collection Update Check:** When renaming or re-parenting `OldPath` -> `NewPath`, Mudroom scans active `CollectionKind::Smart` predicates for `SmartPredicate::HasTag` / `TagSubtree` (and `KeywordMatch` on `kw|*`) matching `OldPath` **or any descendant path `OldPath|*`** (for example, `HasTag("Place|Japan|Kyoto")` when renaming `Place|Japan`). If any match, an inline banner/checkbox (`"Update 2 Smart Collections referencing 'Place|Japan'?"`, default **checked**) atomically updates their `SmartPredicate` via `UpsertCollection` in the same `BatchId` batch!
   - *(Proposed `[P1]` CRDT optimization)*: Add `CatalogOp::RenameTagSubtree { from: TagPath, to: TagPath, merge_on_collision: bool }` (or keep deterministic `BatchId` per-asset ops for backward compatibility with older checkouts until `[P1]` protocol bump).
5. **100% Keyboard & Mobile Touch Parity (Zero Drag-Only Traps):**
   - `T`: Opens instant fuzzy tag-assign popover (`Enter` applies/creates tag across selection).
   - `B`: Adds selection to the designated **Target Collection** (Lightroom-style shortcut; right-click any Static collection -> `"Set as Target Collection"`).
   - `Shift+M` / Context Menu -> `"Move Tag Under..."`: Fuzzy parent picker with identical cycle & collision guards.
   - `CompactMobile` / `CompactLandscape`: Long-press multi-select + bottom `>= 44x44 pt` action bar (`Tag`, `Add to Collection`, `Save Smart Filter`, `Edit`).

---

## 6. Trivial Collections, Instant `search_dsl` Search & 1-Click Smart Collections

### 6.1 Instant Search DSL Bar (`mudroom_core::search_dsl`)

The Catalog header embeds a single unified Search DSL bar backed at `0 ms` by `mudroom_core::search_dsl::parse_query` (`crates/mudroom-core/src/search_dsl.rs`):

- **Zero-latency validation & chips:** Every keystroke parses into `ParsedQuery` (`SmartPredicate` AST) in-memory (`wasm32`-clean). Syntax errors highlight the exact `TextSpan` with `SearchParseError::format_with_input` hint without clearing the last valid result set (LKG stability).
- **Composable visual filter pills:** Clicking a Tag node, Location facet, Rating/Flag/Color toggle, or Collection renders removable filter chips synced bidirectionally with the DSL bar (e.g., `tag:Place|Japan|* rating:>=4 flag:pick -person:cluster:*`).
- **Scoped autocomplete:** Typing `tag:`, `person:`, `exif.`, `cull.`, `ingest.`, `loc:`, `col:`, `captured:`, `near:`, `source:` (`@human` / `@auto` / `@rejected`) completes live against `CatalogState` facets and `TagSchemaProvider` keys ([`search-and-tags.md`](search-and-tags.md) §5).
- **Exact Evaluator Parity:** Local Store queries use SQLite SQL pushdown (`typed_tags`, `catalog_fts`, `tags`, `locations`); in-memory filtering and `CollectionKind::Smart` evaluation use `SmartPredicate::matches_in` so live search results and saved Smart Collections always match 100%.

### 6.2 1-Click "Create Collection from Filter / Search" (`CollectionKind::Smart`)

Creating a Smart Collection is deliberately a **one-action flow** (zero multi-step wizard required):

1. **Trigger:** Click **`+ Smart Collection`** beside the Search DSL bar (`Cmd/Ctrl+Shift+S`), or drag a Tag / Filter Chip / Search Bar handle into the Collections pane (Matrix Row 6).
2. **Materialization:** Compiles the current filter AST into `SmartPredicate`, validates depth (`<= MAX_QUERY_DEPTH = 32`), generates a sensible default name from the active terms (e.g., `"Japan · 4★+ · Pick"`), and persists `Collection { id, name, parent_id, role: CollectionRole::SmartAlbum, kind: CollectionKind::Smart { query }, sort_order }` via `CatalogOp::UpsertCollection` with inline rename focus.
3. **Editing & Cloning:** Right-clicking any Smart Collection offers **`Load Query into Search Bar`** (live preview/tweak + **`Update Smart Collection`** or **`Save as New Smart Collection`**), **`Convert to Static Snapshot`** (freezes current hits into `CollectionKind::Static`), **`Move to Set`**, and **`Delete`**.

### 6.3 Static Albums & Collection Sets (`Static` + `Container`)

- **Collection Sets / Projects (`CollectionKind::Container`, `CollectionRole::{Set, Project, Group}`):** Nestable organizational folders (`parent_id: Option<CollectionId>`) with rolled-up asset/collection counts.
- **Static Albums (`CollectionKind::Static`, `CollectionRole::Album`):** Explicit curated sets of `VariantRef` (`(asset_id, variant_id)`), supporting virtual copies (`crates/mudroom-catalog/src/model.rs:877`), custom drag-reorder (`order_key`), `B` Target Collection quick-add, and multi-selection removal (`RemoveCollectionItem`).

---

## 7. People Cluster, Auto-Tag & `LinkSuggestion` Review Integration

### 7.1 People Cluster & Auto-Tag Triage ([`people-search.md`](people-search.md))

Without duplicating `UiMode::People`'s full dedicated workspace, `Catalog` exposes quick triage filters and inline controls directly over the shared `ContactSheetGrid` and `LoupeDetailView`:

- **Instant Triage Pivots:** One-click facet pills for **`Unnamed Faces`** (`unnamed_faces:>0`), **`Auto-Tags Pending`** (`source:auto`), and **`Low Confidence`** (`source:auto confidence:<0.75`).
- **Inline Face & Tag Provenance Controls:**
  - On `ContactSheetGrid` / Inspector / `LoupeDetailView` (`F` face-box overlay): `Auto` tags and `FaceRegion`s render with dashed amber styling and confidence (`"Alice (0.91)"`), offering 1-click **`✓` Confirm (`Human`)**, **`×` Reject (`Rejected` tombstone — `DismissedAutoTag` / `NotAFace` / `WrongPerson`)**, or **Reassign**.
  - **People Cluster Strip (`CatalogSurfaceMode::PeopleClusters`):** Shows unnamed `ClusterId` avatars sorted by photo count descending with inline `"Name person..."`, `"Merge into..."`, and `"Hide cluster"` (`IgnoredCluster`) actions, plus `"Open in People View"` for full cluster splitting.

### 7.2 Cross-Ingest & Late-Original `LinkSuggestion` UI Triage (`[planned]`)

When cross-ingest reconciliation encounters ambiguous ties (e.g., rapid burst shots with identical camera/timestamp or fuzzy matches below auto-link confidence), `mudroom-catalog` (`crates/mudroom-catalog/src/matching.rs`, CLI `mud catalog link {list, confirm, reject}`) emits `LinkSuggestion` records (`pending`, `confirmed`, `rejected`) rather than silently merging; the UI/PWA triage drawer (`CatalogWorkspaceState.pending_links` & `/api/catalog/links*`) remains `[planned]`:

- **Triage Badge (`Links (N)`):** Whenever `pending_links` is non-empty, `Catalog` displays an unobtrusive header badge (`Links (N)`).
- **Side-by-Side Verification:** Opening the `LinkSuggestions` drawer/surface renders each candidate pair using the **shared `CompareView`** (offline `.lrcat`/proxy surrogate vs. newly scanned RAW/backup), displaying confidence score, perceptual `dHash`/`pHash` Hamming distance, EXIF delta, and candidate `Location`s.
- **1-Click Safe Resolution:**
  - **Confirm Link / Promote Surrogate:** Atomically merges/promotes the surrogate to canonical `blake3` `AssetId`, migrating all tags, ratings, collections, variants, and face regions with full Undo/CRDT convergence.
  - **Reject:** Marks the `LinkSuggestion` as `Rejected` so future scans never re-propose the false match.

### 7.3 Checkout Status, Multi-Repo Sync Link & 8-Format Converter

- The top Checkout strip retains `CatalogCheckoutUiStatus` (`Online` / `Offline · K pending`) from `crates/mudroom-ui/src/catalog_panel.rs`, adding a quick `Sync` trigger and deep-link to **`I/O -> Repos & Sync`** ([`io-view.md`](io-view.md) §3) when multi-repo ahead/behind status needs attention.
- The collapsible **8-Format Star-Topology Converter** drawer (`Canonical`, `XMP`, `Lightroom`, `Capture One`, `darktable`, `digiKam`, `Photo Mechanic`, `Apple Photos` via `CatalogFormatUi`) remains cleanly accessible without crowding the primary `ContactSheetGrid` canvas.

---

## 8. Publish from `Catalog` View (Arbitrary Groups & Multi-Target Delivery)

Publishing happens directly from **`Catalog` View** (`UiMode::Catalog`) rather than forcing photographers into a separate top-level Publish mode. Photographers select any arbitrary group of photos in `Catalog` — an ad-hoc grid multi-selection, a curated Static Album, a live Smart Collection, a Tag branch, or an instant `search_dsl` result — choose render & metadata options, and ship incrementally to one or more targets.

### 8.1 Arbitrary Group Selection (`PublishScope`) & Zero-Sprawl Trigger

`Publish...` (`Cmd/Ctrl+Shift+P`, Top Bar CTA, `ContactSheetGrid` selection bar / context menu, Tag/Collection context menu, or `CompactMobile` `>= 44x44 pt` bottom action bar) accepts any of four `PublishScope` sources:

1. **`Selection(Vec<VariantRef>)`:** Any ad-hoc multi-selection in `ContactSheetGrid` (`selected_ids`, including specific virtual-copy `VariantId`s), or dragging selected tiles onto a pinned **Publish Target** drop slot in the Explorer sidebar (`DragPayload::Assets` -> `DropTarget::PublishTarget`).
2. **`Collection(CollectionId)`:** Any `CollectionKind::Static` album, `CollectionKind::Smart` live query, or `CollectionKind::Container` set (flattening nested collections with deterministic `(asset_id, variant_id)` deduplication).
3. **`TagFilter(TagPath)`:** Any Tag Hierarchy Explorer node (`kw|*`, `person|*`, `geo|*`, or typed namespace subtree).
4. **`SearchQuery(SmartPredicate)`:** Whatever active `search_dsl` AST / filter chip stack is currently displayed in `Catalog`.

Clicking `Publish...` opens a non-blocking **Publish Sheet** (`Desktop`/`Tablet` dialog; `CompactMobile`/`CompactLandscape` full-height modal sheet) with saved **Target + Render Presets** and a live incremental preflight diff.

### 8.2 Strict Layering & Workflow Coordination (`Catalog` View Coordinates; Engines Stay Workflow-Agnostic)

Consistent with [`architecture.md`](architecture.md) §1.1, `mudroom-catalog`, `mudroom-io`, and `mudroom-edit` stay strictly **workflow-agnostic**: **`Catalog` View (`mudroom-ui` + `mudroom-ui-core`)** (and `mud catalog publish` / `mud io publish` CLI orchestrators) coordinates the 5-stage pipeline:

```text
Catalog View (PublishScope: Selection | Collection | TagFilter | SearchQuery)
  │
  ├─► 1. Resolve (mudroom-catalog + ReadThroughMediaCache)
  │      Expand VariantRefs, compute publish_fingerprint, inspect PublishRecord
  │      provenance (Unchanged | New | Modified | Removed) & offline reachability.
  │
  ├─► 2. Fetch on Demand (mudroom-io)
  │      Stream missing FullOriginal bytes from highest-priority Online Location
  │      into bounded ReadThroughMediaCache (or surface PublishOffline §8.4).
  │
  ├─► 3. Render Deliverables (mudroom-edit + libimg.dag@v1, or Original pass-through)
  │      Apply EditDelta / StyleProfile / CropSpec + PublishPreset options:
  │      format, max edge / physical print size, output sharpen, ICC + BPC,
  │      MetadataPolicy, PathTransform naming, and optional watermark.
  │
  ├─► 4. Ship via Durable WAL (mudroom-io WalUploadQueue / SeenStore)
  │      Chunked/resumable cloud, NAS, filesystem, or service-API uploads with
  │      ResourcePreset concurrency, rate caps, and crash-safe resume/retry.
  │
  └─► 5. Record Raw Provenance (mudroom-catalog)
         Commit non-secret PublishRecord / raw typed KV provenance + remote_item_id
         so future re-publishes skip unchanged assets or replace/retract cleanly.
```

**Render & Delivery Options (`PublishPreset`, matching [`architecture.md`](architecture.md) §2 Step 4 & [`edit.md`](edit.md) §2):**

| Option Group | Supported Controls | Engine & Boundary Notes |
| :--- | :--- | :--- |
| **Output Format & Quality** | `JPEG` (quality `1..=100`, `4:4:4`/`4:2:0`), `JXL`, `AVIF`, `WebP`, `PNG`, `TIFF` (`8`/`16`-bit RGB or CMYK), or `Original` pass-through | Rendered in a single linear-light `libimg.dag@v1` pass (zero intermediate lossy round-trips). `Original` streams raw bytes directly via `mudroom-io` (reflink/hardlink on same-volume `file://` when unmodified). |
| **Sizing & Output Sharpening** | `Original`, `LongEdge(px)`, `FitBox { width, height }`, `ShortEdge(px)`, or `PhysicalPrint { width_in, height_in, ppi }` + `SharpenPreset::{None, Screen, Matte, Glossy}` | Uses `libimg` linear-light resampling and `sharpen_for_output_rgba_f32` tuned for screen vs. print media. |
| **Color Space & Soft-Proof** | `sRGB`, `DisplayP3`, `AdobeRGB`, `ProPhotoRGB`, or custom ICC profile (`Perceptual \| RelativeColorimetric \| Saturation`, BPC, optional `ISO 21496-1` Ultra HDR gain-map) | Powered by `libimg` `SoftProofTransform`; enforces embedded ICC/CICP profile parity across social, web, and print targets. |
| **Metadata & XMP Policy** | `MetadataPolicy::{KeepAll, WebSafe, StripAllExceptColor}` + optional keyword/caption include/exclude | Uses `libimg` `scrub_exif` / `scrub_xmp_preserving_gain_map` (`WebSafe` strips GPS coordinates & camera serials while preserving `dc:creator`, `dc:rights`, `dc:title`, `dc:description`, and `dc:subject`). |
| **Naming & Watermark** | `PathTransformConfig` template (`crates/mudroom-core/src/transform.rs`), sequence numbering, collision policy, optional text/SVG corner watermark | Applied non-destructively to rendered exports only; camera originals and catalog CRDT recipes are never mutated. |

### 8.3 Multi-Target Publisher Matrix (`PublishTarget`) & Zero-Secret Auth Boundaries

| Target | URI / Config Surface | Upload, Album Sync & Retract Semantics | Credential & Security Boundary |
| :--- | :--- | :--- | :--- |
| **Filesystem & NAS** (`file`, `smb`, `nfs`, `sftp`) | `file://`, `smb://`, `sftp://` (`NasConfig` in `crates/mudroom-core/src/schema.rs`); `nfs://` via OS mount `file://` *(planned native `nfs://`)* | Uses `mudroom-io` endpoints + `PathTransform` folder/filename templates + `CollisionPolicy`. Optional subfolder per collection/album; retract deletes exported derivative inside target root only (`RelPath` jailed, never touches catalog originals). | SSH agent, `key_passphrase_env`, `password_env`, or OS Keychain/Keystore (`PlatformFileBridge`). Zero secrets persisted in catalog or `.mudroom.toml`. |
| **Google Drive & Cloud Storage** (`gdrive`, `s3`/`r2`, `gs`, `az`, `dropbox`, `box`, `onedrive`) | `CloudConfig` (`GDriveConfig`, `S3Config` incl. Cloudflare R2/MinIO/Ceph, `GcsConfig`, `AzureConfig`, `DropboxConfig`, `BoxConfig`, `OneDriveConfig` in `crates/mudroom-core/src/schema.rs`) | Streams via `mudroom-io/src/cloud/mod.rs` resumable/multipart engines (`256 KiB` Drive chunk align, `8 MiB` multipart, `SeenStore` WAL resume). Maps albums/scopes to folder prefixes; supports overwrite/replace & remote delete on retract. | Strictly `OAuth2EnvConfig` / named `*_env` vars (`validate_env_name`) or OS Keychain/Keystore; `Redactor` (`crates/mudroom-cli/src/doctor.rs`, enforced in `crates/mudroom-cli/src/ui.rs`) scrubs all logs/APIs. |
| **Google Photos** *(`[planned]`)* | `gphotos://<album_or_library>` (`GPhotosConfig` + `OAuth2EnvConfig`) | Resumable byte upload to Library API `uploads` + `mediaItems:batchCreate` + `albums.create` / `albums:batchAddMediaItems` with `dc:description` (scoped strictly to app-created albums/media under `photoslibrary.appendonly` / `*.appcreateddata`). Transcodes RAWs via `libimg` when target requires web formats; stores `mediaItem.id` in `PublishRecord.remote_item_id`. Because Google Photos has `supports_replace = false` and forbids 3rd-party library deletion, `Modified` uploads a new item (and optionally swaps it in the Mudroom-created album) while Retract removes from the app-created album (`albums:batchRemoveMediaItems`) and marks `PublishRecord` `Retracted`. | OAuth 2.0 PKCE + refresh token stored strictly in OS Keychain/Keystore or named env vars (`MUDROOM_GPHOTOS_*`); never written to CRDT logs, `.mudroom.cat.json`, or CLI `argv`. |
| **Apple Photos** *(`[planned]`)* | `applephotos://<album_or_bundle>` (`ApplePhotosAdapter` in `crates/mudroom-catalog/src/apple_photos.rs`) | **macOS / iOS native:** PhotoKit bridge (`PHPhotoLibrary` / `PHAssetCreationRequest` + `PHAssetCollectionChangeRequest`) imports rendered deliverables or originals+XMP directly into system Photos & target albums. **Linux / Windows / PWA / cross-platform:** exports portable `apple_photos_manifest.json` (`ApplePhotosManifest`, `ApplePhotosManifestAlbum`) + rendered media + `.xmp` sidecars via `mudroom-io`. | Native PhotoKit uses OS TCC library authorization prompt (no static secrets); bundle export requires zero remote credentials. |
| **Flickr** *(`[planned]`)* | `flickr://<photoset_or_stream>` (`FlickrConfig`) | Flickr Upload API (`upload`) & in-place **`replace`** API (keyed by `PublishRecord.remote_item_id` so re-publishing edited photos preserves Flickr URLs, comments, and faves!) + `flickr.photosets.{create,addPhoto,removePhoto}` + title/description/tags/privacy (`public`/`friends`/`family`) & license mapping. | OAuth 1.0a token + token secret held strictly in OS Keychain/Keystore or named env vars (`MUDROOM_FLICKR_*`); signed via `Authorization` header, never CLI `argv` or CRDT ops. |
| **Extensible Target Adapters** *(`[planned]`)* | `PublishTargetAdapter` trait / plugin slot (`immich://`, `smugmug://`, `zenfolio://`, `pixieset://`, WebDAV, or CLI/MCP webhook) | Capability-driven descriptor (`scheme`, `supports_replace`, `supports_retract`, `supports_albums`, `allowed_formats`, `max_edge_px`) + `SecretRef` binding + `upload_batch` / `retract_batch`. New targets register cleanly without altering `Catalog` UI or `mudroom-catalog` schemas. | Every adapter declares `SecretRef` env/Keychain keys checked by `mud doctor` and scrubbed by `Redactor`. |

### 8.4 Offline & Proxy Source Clarity (`PublishOffline`)

Because `Catalog` View allows browsing and selecting `100,000+` assets even when external drives, NAS shares, or cloud originals are disconnected, Publish preflight evaluates `ReadThroughMediaCache` and `AssetLocationsView` for every item in `PublishScope`:

1. **Online Pull:** If `FullOriginal` is absent from local cache but at least one `Location` holding it is `Online`, `mudroom-io` transparently fetches the original bytes into the bounded `ReadThroughMediaCache` before `libimg` renders.
2. **Explicit `PublishOffline` State (Fail-Closed Default):** If `FullOriginal` is absent locally and **every** `LocationBinding` holding it is `Offline`, preflight flags those items with **`PublishOffline`** and names the exact missing replicas (e.g., `"4 originals unreachable — located on Studio NVMe (Offline) & Home NAS (Offline)"`).
3. **No Silent Proxy Degradation:** By default, Publish refuses to silently downgrade offline originals (`SkipOffline` or `QueueUntilOnline` via `WalUploadQueue`). Only when a local `SmartProxy2048` is cached may the user explicitly opt into **"Allow Smart Preview (2048 px) Fallback"** — which marks the resulting `PublishRecord` with `source_tier: SmartProxy2048` so connecting the original `Location` later automatically surfaces the item as `Modified` / stale for full-res replacement.

### 8.5 Raw Publish Provenance & Incremental Idempotency (`PublishRecord`)

To preserve strict `mudroom-catalog` vs. View separation, `mudroom-catalog` stores **only raw, view-agnostic publish provenance** (no UI sheet state, preset layouts, or credentials):

- **Data model (`PublishRecord` / typed KV provenance + optional `[P1]` `CatalogOp::RecordPublish` / `RetractPublish`):**
  - Keyed by `(target_id, scope_id, asset_id, variant_id)` (where `scope_id: Option<String>` isolates collection/query/tag scopes sharing one `target_id`, mirrorable in `publish|<target_id>|...` KV metadata and CRDT `events/*.ndjson`).
  - Fields: `scope_id: Option<String>`, `publish_fingerprint: [u8; 32]`, `source_tier: PublishSourceTier` (`FullOriginal | SmartProxy2048`), `remote_item_id: Option<String>`, `remote_url: Option<String>` (canonical permalink only, e.g., `productUrl` — **never** ephemeral/signed query-token URLs such as short-lived `baseUrl`), `published_at_ms: i64`, `status: PublishStatus` (`Published | Retracted | Failed`).
- **Deterministic Fingerprint Formula (length-prefixed framing):**
  `publish_fingerprint = blake3(len_prefix(asset_id) || len_prefix(variant_id) || edit_recipe_hash || metadata_hash || render_preset_hash || target_config_hash)` (domain-separated length-prefixed framing prevents variable-length `variant_id` boundary ambiguity; `target_config_hash` covers **only** non-secret destination/format settings and never tokens/credentials).
- **Idempotent Incremental Sync (3-Way Diff):** Re-publishing any selection, collection, tag, or query to a target classifies every item before transferring bytes:
  1. **`Unchanged` (Skip):** Matching `Published` `PublishRecord` exists for `(target_id, scope_id, asset_id, variant_id)` with identical `publish_fingerprint` and `source_tier >= required_tier` -> **`0` renders, `0` uploads** (repeated runs are strictly idempotent; `--force` overrides when requested).
  2. **`New` / `Modified` (Upload or Replace):** Newly added asset/variant, edited `EditDelta`/`StyleProfile`, changed metadata/XMP, changed render/target settings, or `SmartProxy2048` -> `FullOriginal` upgrade -> renders and uploads (using in-place replace when `supports_replace == true`).
  3. **`Removed` (Optional Retract):** For collection/tag/query-scoped targets (`scope_id: Some(..)`), assets previously `Published` for `(target_id, scope_id)` that are no longer in the group appear in a non-destructive **"Removed from group (Retract)"** bucket (explicit opt-in or target policy; isolated by `scope_id` so retracting from one album never affects another album on the same target): calls `retract_batch` when `supports_retract == true` and writes a `Retracted` tombstone.

---

## 9. CLI & `RemoteHttpBackend` (PWA) Parity & Security

| Capability | CLI (`mud catalog`) | HTTP/SSE PWA Backend (`mud ui --web`) |
| :--- | :--- | :--- |
| **Search & Facets** | `mud catalog search <CATALOG> --query "<DSL>" --json` | `POST /api/catalog/search`, `POST /api/catalog/facets` (returns hierarchical tree counts + `auto_pending_count`) |
| **Tag & Hierarchy CRUD** | `mud catalog tag ...` (`[planned]` `mud catalog tag {rename, move, merge, delete-subtree}` atomic batch ops) | `[planned]` `POST /api/catalog/tags/batch` (assign, remove, provenance confirm/reject, atomic rename/re-parent/merge/delete with cycle & collision checks) |
| **Collections CRUD (Static / Smart / Set)** | `[planned]` `mud catalog collection {list, create, update, delete, add-items, remove-items, reorder}` | `[planned]` `GET/POST/PATCH/DELETE /api/catalog/collections`, `POST /api/catalog/collections/{id}/items` |
| **Publish from `Catalog` View** | `[planned]` `mud catalog publish <CATALOG> (--query "<DSL>" \| --collection <ID> \| --tag <PATH> \| --assets <IDS>) --target <URI> [--preset <NAME>] [--retract-removed] [--allow-proxy-fallback] [--force] [--dry-run]` (aligns with `mud io publish`) | `[planned]` `POST /api/catalog/publish/plan` (incremental + `PublishOffline` diff), `POST /api/catalog/publish/run` (render + `mudroom-io` WAL upload, progress via `/api/events` SSE), `GET /api/catalog/publish/records` |
| **Shared Previews & Lazy Escalation** | `mud io preview-remote <url>` / `libimg.probe@v1` | `[planned]` `GET /api/io/preview?asset_id=...&tier=embedded\|512\|2048\|roi` (shared with `I/O -> Cull` & `Edit`; `frame_epoch` cancellation headers) |
| **People & `LinkSuggestion` Triage** | `mud catalog link {list, confirm, reject}` (landed); `[planned]` `mud catalog people ...` (`people-search.md`) | `[planned]` `GET /api/catalog/links`, `POST /api/catalog/links/{id}/{confirm,reject}`, `POST /api/catalog/people/cluster` |
| **Open, Sync & 8-Format Convert** | `mud catalog {inspect, init, convert, merge, verify, checkout, sync}` | `GET /api/catalog/config`, `POST /api/catalog/{open,convert,sync}` |

All HTTP endpoints enforce bearer/cookie auth (`HttpOnly; SameSite=Strict; Path=/api`), `Redactor` secret scrubbing (`crates/mudroom-cli/src/ui.rs`), `RelPath` traversal jailing, and fail-closed offline behavior for destructive deletes/merges in PWA mode (`specs/ui-platforms.md` §3.4–3.5).

---

## 10. Phased Rollout & Non-Goals

### Rollout Phases

- **`[P0]` Shared `ContactSheetGrid`, Scroll Virtualization & Search Bar:**
  - Extract pure `ContactSheetState` / `ContactSheetSelection` in `mudroom-ui-core` and render one shared GPU-virtualized `ContactSheetGrid` (`ScrollArea::show_rows` + `< 1 ms` `libimg` embedded/scaled decode + `SlabPriority::Priority`/`FgGuard`) used identically by `I/O -> Ingest`, `I/O -> Cull`, and `Catalog`.
  - Eliminate `.take(...)` caps in `crates/mudroom-ui/src/catalog_panel.rs` (`facets` + `assets` + `converter` diagnostics).
  - Wire `mudroom_core::search_dsl::parse_query` into the `Catalog` search bar with live error spans, filter chips, and 1-click **`+ Smart Collection`** (`CatalogOp::UpsertCollection`).
- **`[P1]` Tag Hierarchy Explorer CRUD, DnD Matrix, Batch CRDT Ops & Publish Core:**
  - Build the hierarchical `TagExplorerState` tree with recursive deduplicated count rollup, `auto_pending_count` pills, inline Create/Rename/Merge/Delete, and optional `TagVocabCrdt` (`UpsertTagVocab`/`RemoveTagVocab`) for unassigned vocabulary nodes.
  - Implement the full Drag-and-Drop Matrix (§5.1) with cycle detection (`TagHierarchyError::CycleDetected`), explicit collision resolution modal (`Merge | Rename | Cancel`), namespace guards, atomic `BatchId` rewrites, Smart Collection predicate sync, and keyboard/mobile (`T`, `B`, `>= 44x44 pt` sheet) parity.
  - Wire `ContactSheetGrid` -> shared `LoupeDetailView` / `CompareView` (`LoupeHostMode::Catalog` <-> `Edit` handoff).
  - Land `PublishSheetState`, `PublishScope` (`Selection | Collection | TagFilter | SearchQuery`), `PublishPreset` (`libimg.dag@v1` / `MetadataPolicy`), `PublishOffline` preflight, raw `PublishRecord` incremental diffing, and first-wave targets (`file`/`smb`/`sftp`, `gdrive`, `s3`/`r2`/`gs`/`az`/`dropbox`/`box`/`onedrive`).
- **`[P2]` People Cluster Strip, `LinkSuggestion` Triage, Service Publishers & Geometry/CDP Gate Coverage:**
  - Integrate inline People cluster naming/merge/split + `FaceRegion` `Auto`/`Human`/`Rejected` confirm/reject controls (`people-search.md`) and `LinkSuggestion` side-by-side `CompareView` cross-ingest triage (`[planned]`).
  - Add `Google Photos` (`gphotos://`), `Apple Photos` (`applephotos://` PhotoKit host bridge + `ApplePhotosAdapter` manifest fallback), `Flickr` (`flickr://` upload/replace + photosets), and extensible `PublishTargetAdapter` plugin registration.
  - Cover all `Catalog` layout tiers, tag-tree virtualization, DnD safety invariants, Publish preflight/idempotency, and keyboard parity in `ui_geometry_invariants`, `feature-map.toml`, and `MUDROOM_REQUIRE_CDP=1` headless browser gates.

### Non-Goals

- **No duplicate multi-image grid or loupe implementations:** `I/O -> Ingest`, `I/O -> Cull`, and `Catalog` MUST share `ContactSheetGrid`; `I/O -> Cull`, `Catalog`, and `Edit` MUST share `LoupeDetailView` / `CompareView`.
- **No view schemas, hotkeys, drag-and-drop state, or raw secrets inside `mudroom-catalog`:** Core catalog storage remains strictly workflow-agnostic raw KV tags, hierarchies, predicates, raw `PublishRecord` provenance, and CRDT state (never storing UI presets or OAuth/API secrets).
- **No Rust code modifications in this specification:** Implementation slices land in follow-on `[P0]`–`[P2]` tasks after review of this spec.
