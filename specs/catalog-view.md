---
title: Mudroom Catalog View, Shared ContactSheetGrid, Tag Hierarchy CRUD/DnD, & Instant Collections
status: review
summary: Catalog View state, shared GPU-virtualized ContactSheetGrid, Tag Hierarchy Explorer CRUD and drag-and-drop matrix, instant search_dsl and Smart Collections, and People/LinkSuggestion triage.
updated: 2026-12-30
---

# Mudroom `Catalog` View, Shared `ContactSheetGrid`, Tag Hierarchy CRUD/DnD, & Instant Collections

- **Status:** `review` — Architecture, shared `ContactSheetGrid` contract, `CatalogWorkspaceState`, Tag Hierarchy Explorer CRUD, drag-and-drop safety matrix, instant `search_dsl` + 1-click Smart Collections, and People / `LinkSuggestion` triage specification ready for owner review.
- **Companion specs:** [`architecture.md`](architecture.md) (§1.1 strict workflow-agnostic engines vs. bundled views), [`search-and-tags.md`](search-and-tags.md) (typed `TagKey`/`TagValue`, provenance CRDT, `search_dsl`, `SmartPredicate`), [`io-view.md`](io-view.md) (`I/O` View, `ReadThroughMediaCache`, `I/O -> Cull`, & shared `LoupeDetailView` / `CompareView` §7.2), [`people-search.md`](people-search.md) (face regions, clusters, `Auto`/`Human`/`Rejected` provenance), [`ui-platforms.md`](ui-platforms.md) (`UiMode::Catalog`, `LayoutClass`, `ScrollArea::show_rows` virtualization, `MudroomPalette`), [`adapters.md`](adapters.md) (8-format catalog interoperability), [`edit.md`](edit.md) (shared loupe & downstream editing).
- **Grounded codebase surfaces:**
  - `crates/mudroom-core/src/search_dsl.rs` (`parse_query`, `ParsedQuery`, `QueryTerm`, `SearchParseError`, `MAX_QUERY_DEPTH`)
  - `crates/mudroom-catalog/src/model.rs` (`TagPath`, `TagKey`, `TagKind`, `TagValue`, `TagProvenance`, `RejectReason`, `Collection`, `CollectionId`, `CollectionKind`, `CollectionRole`, `SmartPredicate`, `VariantRef`)
  - `crates/mudroom-catalog/src/crdt.rs` (`CatalogState`, `AssetCrdt`, `CollectionCrdt`, `TypedTagCrdt`, `CatalogOp`, `CatalogEvent`, `HlcTimestamp`)
  - `crates/mudroom-catalog/src/store.rs` (`CatalogCheckout`, `SqliteCatalogStore`, `CatalogSearchQuery`) & `crates/mudroom-catalog/src/postgres_store.rs` (`PostgresCatalogStore`)
  - `crates/mudroom-ui-core/src/catalog.rs` (`CatalogUiState`, `CatalogAssetRow`, `CatalogFacets`, `CatalogFacetEntry`, `CatalogCheckoutUiStatus`)
  - `crates/mudroom-ui/src/catalog_panel.rs`, `crates/mudroom-ui/src/app.rs`, `crates/mudroom-ui/src/theme.rs`
  - `crates/mudroom-cli/src/catalog.rs` (`mud catalog`) & `crates/mudroom-cli/src/ui.rs` (`/api/catalog/*`)

---

## 1. Purpose, Core Invariants & Grounded Baseline

The **`Catalog` View** (`UiMode::Catalog`) is Mudroom's high-speed library browser, taxonomy manager, and collection organizer. Photographers use it to browse `100,000+` assets at GPU refresh rates, build and reorganize deep tag hierarchies with full CRUD and natural drag-and-drop, filter instantaneously via the unified Query DSL, turn any search or tag filter into a live Smart Collection in one click, curate static Albums / Collection Sets, and triage People clusters and incoming cross-ingest link suggestions.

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
| Shared GPU-virtualized `ContactSheetGrid`, Tag Hierarchy Explorer CRUD/DnD, 1-click Smart Collections, & People / `LinkSuggestion` triage | **Proposed** (`[P0]`–`[P2]`) | Replaces bounded `.take(...)` lists with shared `ContactSheetGrid` (`show_rows` + `< 1 ms` `libimg` decode), adds full Tag Explorer CRUD + DnD matrix, 1-click Smart Collection creation, People cluster triage, and `[planned]` `LinkSuggestion` cross-ingest review. |

---

## 2. Two Shared Canvas Components (`ContactSheetGrid` + `LoupeDetailView`)

To guarantee identical rendering, keyboard/mouse feel, and `120 Hz` responsiveness across **`I/O -> Ingest`**, **`I/O -> Cull`**, **`Catalog`**, and **`Edit`**, Mudroom factors its media canvases into **exactly two** reusable components inside `mudroom-ui` (backed by pure, `wasm32`-clean state in `mudroom-ui-core`):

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
├── dnd: CatalogDragState                            // Active DragPayload + hovered DropTarget + validity/reason
└── converter_open: bool                             // Collapsible 8-format Star-Topology Converter drawer
```

### 3.2 Layout Adaptation Across `LayoutClass` ([`ui-platforms.md`](ui-platforms.md) §4)

| Surface / Zone | `Desktop` (`>= 960 pt`) | `Tablet` (`720..960 pt`) | `CompactMobile` (`< 720 pt`) / `CompactLandscape` |
| :--- | :--- | :--- | :--- |
| **Top Bar** | Checkout/Multi-Repo pill + Search DSL bar (`mudroom_core::search_dsl`) + 1-click **`+ Smart Collection`** CTA + `Grid \| Loupe \| People \| Links (N) \| Converter` switcher | Same compact bar; `Converter` & `Links` open as modal sheet | Compact Search DSL bar + `+ Smart` icon button + `>= 44 pt` sub-bar (`Browse \| Tags & Cols \| Inspect \| More`) |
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
- **Exact Evaluator Parity:** Local/Postgres queries use SQL pushdown (`typed_tags`, `catalog_fts`, `tags`, `locations`); in-memory filtering and `CollectionKind::Smart` evaluation use `SmartPredicate::matches_in` so live search results and saved Smart Collections always match 100%.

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

### 7.2 Cross-Ingest & Late-Original `LinkSuggestion` Review (`[planned]`)

When cross-ingest reconciliation encounters ambiguous ties (e.g., rapid burst shots with identical camera/timestamp or fuzzy matches below auto-link confidence), `mudroom-catalog` (`[planned]`) emits `LinkSuggestion` records (`pending`, `confirmed`, `rejected`) rather than silently merging:

- **Triage Badge (`Links (N)`):** Whenever `pending_links` is non-empty, `Catalog` displays an unobtrusive header badge (`Links (N)`).
- **Side-by-Side Verification:** Opening the `LinkSuggestions` drawer/surface renders each candidate pair using the **shared `CompareView`** (offline `.lrcat`/proxy surrogate vs. newly scanned RAW/backup), displaying confidence score, perceptual `dHash`/`pHash` Hamming distance, EXIF delta, and candidate `Location`s.
- **1-Click Safe Resolution:**
  - **Confirm Link / Promote Surrogate:** Atomically merges/promotes the surrogate to canonical `blake3` `AssetId`, migrating all tags, ratings, collections, variants, and face regions with full Undo/CRDT convergence.
  - **Reject:** Marks the `LinkSuggestion` as `Rejected` so future scans never re-propose the false match.

### 7.3 Checkout Status, Multi-Repo Sync Link & 8-Format Converter

- The top Checkout strip retains `CatalogCheckoutUiStatus` (`Online` / `Offline · K pending`) from `crates/mudroom-ui/src/catalog_panel.rs`, adding a quick `Sync` trigger and deep-link to **`I/O -> Repos & Sync`** ([`io-view.md`](io-view.md) §3) when multi-repo ahead/behind status needs attention.
- The collapsible **8-Format Star-Topology Converter** drawer (`Canonical`, `XMP`, `Lightroom`, `Capture One`, `darktable`, `digiKam`, `Photo Mechanic`, `Apple Photos` via `CatalogFormatUi`) remains cleanly accessible without crowding the primary `ContactSheetGrid` canvas.

---

## 8. CLI & `RemoteHttpBackend` (PWA) Parity & Security

| Capability | CLI (`mud catalog`) | HTTP/SSE PWA Backend (`mud ui --web`) |
| :--- | :--- | :--- |
| **Search & Facets** | `mud catalog search <CATALOG> --query "<DSL>" --json` | `POST /api/catalog/search`, `POST /api/catalog/facets` (returns hierarchical tree counts + `auto_pending_count`) |
| **Tag & Hierarchy CRUD** | `mud catalog tag ...` (`[planned]` `mud catalog tag {rename, move, merge, delete-subtree}` atomic batch ops) | `[planned]` `POST /api/catalog/tags/batch` (assign, remove, provenance confirm/reject, atomic rename/re-parent/merge/delete with cycle & collision checks) |
| **Collections CRUD (Static / Smart / Set)** | `[planned]` `mud catalog collection {list, create, update, delete, add-items, remove-items, reorder}` | `[planned]` `GET/POST/PATCH/DELETE /api/catalog/collections`, `POST /api/catalog/collections/{id}/items` |
| **Shared Previews & Lazy Escalation** | `mud io preview-remote <url>` / `libimg.probe@v1` | `[planned]` `GET /api/io/preview?asset_id=...&tier=embedded\|512\|2048\|roi` (shared with `I/O -> Cull` & `Edit`; `frame_epoch` cancellation headers) |
| **People & `LinkSuggestion` Triage** | `[planned]` `mud catalog link {list, confirm, reject}`, `mud catalog people ...` (`people-search.md`) | `[planned]` `GET /api/catalog/links`, `POST /api/catalog/links/{id}/{confirm,reject}`, `POST /api/catalog/people/cluster` |
| **Open, Sync & 8-Format Convert** | `mud catalog {inspect, init, convert, merge, verify, checkout, sync}` | `GET /api/catalog/config`, `POST /api/catalog/{open,convert,sync}` |

All HTTP endpoints enforce bearer/cookie auth (`HttpOnly; SameSite=Strict; Path=/api`), `Redactor` secret scrubbing (`crates/mudroom-cli/src/ui.rs`), `RelPath` traversal jailing, and fail-closed offline behavior for destructive deletes/merges in PWA mode (`specs/ui-platforms.md` §3.4–3.5).

---

## 9. Phased Rollout & Non-Goals

### Rollout Phases

- **`[P0]` Shared `ContactSheetGrid`, Scroll Virtualization & Search Bar:**
  - Extract pure `ContactSheetState` / `ContactSheetSelection` in `mudroom-ui-core` and render one shared GPU-virtualized `ContactSheetGrid` (`ScrollArea::show_rows` + `< 1 ms` `libimg` embedded/scaled decode + `SlabPriority::Priority`/`FgGuard`) used identically by `I/O -> Ingest`, `I/O -> Cull`, and `Catalog`.
  - Eliminate `.take(...)` caps in `crates/mudroom-ui/src/catalog_panel.rs` (`facets` + `assets` + `converter` diagnostics).
  - Wire `mudroom_core::search_dsl::parse_query` into the `Catalog` search bar with live error spans, filter chips, and 1-click **`+ Smart Collection`** (`CatalogOp::UpsertCollection`).
- **`[P1]` Tag Hierarchy Explorer CRUD, DnD Matrix & Batch CRDT Ops:**
  - Build the hierarchical `TagExplorerState` tree with recursive deduplicated count rollup, `auto_pending_count` pills, inline Create/Rename/Merge/Delete, and optional `TagVocabCrdt` (`UpsertTagVocab`/`RemoveTagVocab`) for unassigned vocabulary nodes.
  - Implement the full Drag-and-Drop Matrix (§5.1) with cycle detection (`TagHierarchyError::CycleDetected`), explicit collision resolution modal (`Merge | Rename | Cancel`), namespace guards, atomic `BatchId` rewrites, Smart Collection predicate sync, and keyboard/mobile (`T`, `B`, `>= 44x44 pt` sheet) parity.
  - Wire `ContactSheetGrid` -> shared `LoupeDetailView` / `CompareView` (`LoupeHostMode::Catalog` <-> `Edit` handoff).
- **`[P2]` People Cluster Strip, `LinkSuggestion` Triage & Geometry/CDP Gate Coverage:**
  - Integrate inline People cluster naming/merge/split + `FaceRegion` `Auto`/`Human`/`Rejected` confirm/reject controls (`people-search.md`) and `LinkSuggestion` side-by-side `CompareView` cross-ingest triage (`[planned]`).
  - Cover all `Catalog` layout tiers, tag-tree virtualization, DnD safety invariants, and keyboard parity in `ui_geometry_invariants`, `feature-map.toml`, and `MUDROOM_REQUIRE_CDP=1` headless browser gates.

### Non-Goals

- **No duplicate multi-image grid or loupe implementations:** `I/O -> Ingest`, `I/O -> Cull`, and `Catalog` MUST share `ContactSheetGrid`; `I/O -> Cull`, `Catalog`, and `Edit` MUST share `LoupeDetailView` / `CompareView`.
- **No view schemas, hotkeys, or drag-and-drop state inside `mudroom-catalog`:** Core catalog storage remains strictly workflow-agnostic raw KV tags, hierarchies, predicates, and CRDT provenance.
- **No Rust code modifications in this specification:** Implementation slices land in follow-on `[P0]`–`[P2]` tasks after review of this spec.
