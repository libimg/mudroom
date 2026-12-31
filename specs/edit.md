---
title: Mudroom Edit Engine, Bulk Batching, & Stock Visual Editor
status: review
summary: Query-driven bulk editing, bounded parallel proxy execution, atomic CRDT batch undo, human/agent CLI, editor matrix, and Stock Edit View.
updated: 2026-12-30
---

# Mudroom Edit Engine, Bulk Batching, & Stock Visual Editor

- **Status:** `review` — Architecture, CLI/JSON/CRDT batching contract, major-editor comparative matrix, and Stock Mudroom Edit View specification awaiting owner sign-off before implementation.
- **Companion specs:** [`architecture.md`](architecture.md) (§1 pure-image `libimg` boundary, §2 Step 3 deterministic look grading & 4-tier batch workflow, §4 existing `libimg` primitives), [`adapters.md`](adapters.md) (bidirectional XMP & foreign-namespace passthrough), [`search-and-tags.md`](search-and-tags.md) (unified typed-tag & Query DSL selection), [`people-search.md`](people-search.md) (normalized `RegionRect` & face-overlay ergonomics).
- **Grounded codebase surfaces:**
  - `crates/mudroom-catalog/src/model.rs` (`EditDelta`, `CropRect`, `CurvePoint`, `Variant`, `VariantId`, `VariantRef`, `PairKey`)
  - `crates/mudroom-catalog/src/crdt.rs` (`VariantCrdt`, `CatalogOp::{UpsertVariant, RemoveVariant, SetVariantForeignPassthrough}`, `CatalogEvent`, `HlcTimestamp`)
  - `crates/mudroom-catalog/src/xmp.rs` (`XmpSidecar`, `mudroom:EditDelta`, `mudroom:Variant`, `mudroom:LookProfileId`, lossless foreign passthrough)
  - `crates/mudroom-core/src/search_dsl.rs` (`parse_query`, `ParsedQuery`) & `crates/mudroom-core/src/schema.rs` (`ResourcePreset`, `TransportConfig`)
  - `crates/mudroom-ui-core/src/layout.rs` (`UiMode`, `LayoutMode`, `MOBILE_BREAKPOINT_PX`, `TOUCH_TARGET_MIN_PX`), `crates/mudroom-ui-core/src/catalog.rs`, `crates/mudroom-ui/src/app.rs`, `crates/mudroom-ui/src/catalog_panel.rs`, `crates/mudroom-ui/src/theme.rs`

---

## 1. Design Goals & Existing-vs-Proposed Grounding

Photography editing splits into two distinct workloads that existing tools treat awkwardly:

1. **High-volume bulk & agentic editing** — Applying consistent looks, relative exposure/WB nudges, auto-levels, horizon fixes, and selective attribute syncs across **hundreds or thousands of photos** at once, with deterministic previews, bounded parallelism, atomic batch undo, and outlier-only escalation.
2. **Focused individual photo editing** — Inspecting a single hero or outlier frame at `1:1` / `2:1` with live scopes, responsive sliders, keyboard-driven Speed-Edit ergonomics, tone curves, geometry/crop overlays, and virtual copies.

`mud edit` unifies both workloads over **one non-destructive parametric recipe (`EditDelta` + `Variant`)** stored in HLC CRDT events and lossless `.xmp` sidecars.

### 1.1 Grounding: What Exists Today vs. What This Spec Proposes

To keep implementation scoping honest, this document strictly separates **currently wired workspace primitives**, **existing `libimg` engine capabilities documented in [`architecture.md`](architecture.md) §4**, and **proposed `mud edit` extensions**:

| Component | Current Status | Grounded Reality & Location |
| :--- | :--- | :--- |
| Parametric recipe structs (`EditDelta`, `CropRect`, `CurvePoint`, `Variant`, `VariantRef`) | **Implemented** in `mudroom-catalog` | `crates/mudroom-catalog/src/model.rs` (`ev_delta`, `wb_temp_k`, `wb_tint`, `contrast`, `highlights`, `shadows`, `whites`, `blacks`, `clarity`, `vibrance`, `saturation`, `crop`, `rotation_deg`, `tone_curve`, `extra: BTreeMap<String, Value>`). |
| Variant CRDT registers & `.xmp` serialization | **Implemented** in `mudroom-catalog` | `VariantCrdt` + `CatalogOp::{UpsertVariant, RemoveVariant, SetVariantForeignPassthrough}` in `crates/mudroom-catalog/src/crdt.rs`; `mudroom:EditDelta`, `mudroom:Variant`, `mudroom:LookProfileId` in `crates/mudroom-catalog/src/xmp.rs`. |
| Search Query DSL (`SEARCH_DSL`) & resource presets | **Implemented** in `mudroom-core` | `crates/mudroom-core/src/search_dsl.rs` + `crates/mudroom-core/src/schema.rs` (`ResourcePreset::{Quiet, Balanced, Ludicrous}`). |
| Pure-image `libimg` RAW/GPU/Look/Style/Geometry/ContactSheet primitives | **Existing in `libimg`**, **not yet wired** into `Cargo.toml` | Documented in [`architecture.md`](architecture.md) §4 (`libimg-raw`, `libimg-store`, `libimg-wgpu`, `libimg-ops`, `libimg-agent`). Currently `Cargo.toml` wires `libimg-core`, `libimg-io`, and `libimg-codec` only (`rayon` is also not yet in `Cargo.toml`). |
| Relative `EditPatch` resolver, CRDT `batch_id` / `undo-batch`, `EditDelta.extra` typed keys | **Proposed** (`[P0]`/`[P1]`) | Extends `mudroom-core` / `mudroom-catalog` without breaking existing `EditDelta` or `CatalogEvent` backward compatibility. |
| `mud edit` CLI, parallel proxy orchestrator, scene clustering, outlier loop | **Proposed** (`[P0]`/`[P1]`) | New subcommand in `crates/mudroom-cli/src/main.rs` (`Cmd::Edit`) + batch orchestrator in `mudroom-catalog` / dedicated edit module. |
| Stock Mudroom Edit View (`UiMode::Edit`, loupe, scopes, 5 inspector cards, Speed-Edit) | **Proposed** (`[P2]`) | Extends `crates/mudroom-ui-core/src/layout.rs`, `crates/mudroom-ui-core/src/state.rs`, and `crates/mudroom-ui/src/app.rs`. |

---

## 2. Strict `libimg` vs. Mudroom Boundary

Preserving the boundary in [`architecture.md`](architecture.md) §1 ensures `libimg` stays a reusable, pure-image library with zero catalog/workflow sprawl, while Mudroom handles all multi-asset state, parallelism, and persistence.

```text
┌──────────────────────────────────────────────────────────────────────────────┐
│ Mudroom Application Layer (mudroom-cli / mudroom-catalog / mudroom-ui)      │
│  • Search DSL selection (ParsedQuery -> VariantRef list)                     │
│  • EditPatch relative/absolute resolution & clamping                         │
│  • Scene / burst clustering (EXIF gaps, PairKey, pHash, luma histograms)     │
│  • Bounded rayon + tokio fan-out (ResourcePreset + FgGuard yield)            │
│  • CRDT batch_id grouping, HLC events, undo-batch compensations, .xmp sync   │
│  • Outlier triage queue & human/agent CLI + Stock Edit View                  │
└───────────────────────────────┬────────────────────────┬─────────────────────┘
                                │ pure-image calls       │ tile/ROI + GPU
                                ▼                        ▼
┌──────────────────────────────────────────────────────────────────────────────┐
│ libimg Pure-Image Layer (libimg-raw, libimg-ops, libimg-store, libimg-wgpu)  │
│  • SmartRAW unpack/demosaic + DCP/matrix camera profiles                     │
│  • 6-stage StyleProfile: fit_style_from_raw_pairs / develop_raw_with_style   │
│  • LookProfile: extract_look_profile / solve_look_profile / smooth_edit_deltas│
│  • GeometryTransform (RadialDistortion -> Keystone -> Homography -> rot/scale)│
│  • compose_contact_sheet, MetadataPolicy, libimg.dag@v1 single-decode export │
│  • ImageStore / TileSource / IdleSyncPolicy / FgGuard proxy & 1:1 tile cache │
└──────────────────────────────────────────────────────────────────────────────┘
```

### 2.1 Boundary Mapping Across Existing `libimg` Primitives

| `libimg` Capability ([`architecture.md`](architecture.md) §4) | Pure-Image Contract (`libimg`) | Mudroom Orchestrator Responsibility |
| :--- | :--- | :--- |
| **6-stage `StyleProfile`** (`fit_style_from_raw_pairs`, `develop_raw_with_style`, `CubeLut`, `HeadroomStats`) | Fits `T1` `.dcp`, adaptive highlight recovery, vignette/halation, `T2` `ToneCurve1D` + `.cube` 3D LUT, clarity/sharpen, deterministic grain from `1..=64` aligned exemplars; develops 1 image at a time. | Stores named `StyleProfile` refs + `.cube` `blake3` digests in catalog/config; fans out parallel `develop_raw_with_style` over cluster members; tracks `HeadroomStats` & `StyleApplyReport` per asset. |
| **`LookProfile` match/solve** (`extract_look_profile`, `solve_look_profile`, `smooth_edit_deltas`) | Computes `OKLab` tonal/chromatic envelopes (`< 3 ms` on `256–512 px` linear proxy) and returns `SolveResult { delta: libimg_ops::EditDelta, residual_l, residual_c, wb_confidence, clipped_hl_pct, status: Matched \| Clamped \| Outlier, reasons: Vec<OutlierReason> }`. | Resolves hero exemplars, solves across selected query results in parallel, groups burst neighbors for `smooth_edit_deltas`, converts `libimg_ops::EditDelta` into `mudroom_catalog::EditDelta` + `look_profile_id` (see §3.2) for CRDT/XMP persistence, and routes `Clamped`/`Outlier` frames to triage. |
| **`GeometryTransform`** (`RadialDistortion`, `Keystone`, `Homography`, `rotate_deg`, `scale`, `compute_auto_crop`) | Zero-pixel `plan_geometry`, `0 B`-heap inscribed auto-crop, `Bilinear`/`Bicubic`/`Lanczos3` single-pass resample. | Computes Mudroom-side horizon/tilt heuristics (`estimated_tilt_deg`), stores normalized `CropRect` + extended geometry params in `EditDelta`, and triggers `apply_geometry_rgba_f32` on preview/export. |
| **`compose_contact_sheet`** | Renders deterministic `4×4` / `5×4` grids (`Fit` or `1:1 FocusCrop`) with frame-index badges and ROI metadata. | Selects per-cluster reps or outlier frames, invokes `compose_contact_sheet`, and emits sheet paths in `BatchEditReport` for human/agent inspection. |
| **`MetadataPolicy`** (`KeepAll`, `WebSafe`, `StripAllExceptColor`) + `libimg.dag@v1` | Pure byte/image scrubbing (`scrub_exif`, `scrub_xmp_preserving_gain_map`) and multi-branch `srcset` / UltraHDR / CMYK TIFF encoding. | Consumed by **`mud io export` / `mud io publish` / `mud io book`**, which composes catalog `.xmp` metadata, non-destructive `EditDelta` / `StyleProfile` recipes from `mud edit`, and delivery/book presets into `libimg.dag@v1` graphs. |

**Hard Invariant:** `libimg` crates NEVER open SQLite/Postgres catalogs, parse `SEARCH_DSL`, create `Variant` records, manage `batch_id` undo stacks, or spawn shoot-wide job schedulers.

---

## 3. Data Model, Selection, Deltas, Variants, & CRDT Batch Undo

### 3.1 Query-Driven Bulk Selection (`SEARCH_DSL` + Explicit Targets)

Every bulk `mud edit` subcommand accepts a **target selector** evaluated deterministically before any edit runs:

1. **Unified Search DSL (`"<SEARCH_DSL>"`):** Parsed via `mudroom_core::parse_query` (`crates/mudroom-core/src/search_dsl.rs`) and executed via SQLite `WAL + FTS5` / Postgres `typed_tags` pushdown (`specs/search-and-tags.md`), e.g.:
   - `mud edit apply "flag:pick rating:>=4 captured:2026-12-30T16:00:00Z..2026-12-30T18:00:00Z" --ev-rel +0.35`
   - `mud edit match-look "camera:EOS_R5 -tag:bw" --from a1b2c3d4`
2. **Explicit Target Forms:**
   - `--assets <id1,id2,...>` (full `blake3` or unambiguous short prefix), `@selection` (UI active selection), or `--collection <id|name>`.
   - `--variant <variant_id>` (default `"master"`; when omitted on an asset with only `"master"`, targets `"master"`).
3. **Deterministic Ordering & Safety Guardrails:**
   - Targets sort canonically by `(capture_time ASC NULLS LAST, primary_filename ASC NULLS LAST, asset_id ASC, variant_id ASC)` where `primary_filename` is derived from `Asset.locations` (`LocationBinding.rel_path` basename, `NULLS LAST`), keeping `batch` indices, contact-sheet labels (`#01..#20`), and `smooth_edit_deltas` burst windows reproducible.
   - **Blast-radius guard:** Non-dry-run mutations touching `> 100` assets (configurable via `edit.confirm_over` in config) require `--yes` (or `--confirm-batch` in agent mode) when `--dry-run` was not used, preventing accidental catalog-wide overwrites.

### 3.2 `EditDelta` Representation & Proposed `EditPatch` Algebra

The existing `EditDelta` struct in `crates/mudroom-catalog/src/model.rs` already captures the core parametric recipe (`ev_delta`, `wb_temp_k`, `wb_tint`, `contrast`, `highlights`, `shadows`, `whites`, `blacks`, `clarity`, `vibrance`, `saturation`, `crop`, `rotation_deg`, `tone_curve`, and `extra: BTreeMap<String, serde_json::Value>`).

To support **both** absolute assignment ("set exposure to `+0.5 EV`") and relative bulk nudging ("brighten every selected photo by `+0.3 EV` regardless of its current EV") cleanly, Mudroom introduces a zero-I/O **`EditPatch`** type (proposed in `mudroom-core` / `mudroom-catalog`):

```rust
pub enum PatchValue<T> {
    Set(T),
    Clear,
}

pub enum ScalarOp {
    Set(f64),   // Replace field with finite value (e.g., --ev +0.5)
    Add(f64),   // Relative delta from current effective value (e.g., --ev-rel +0.3)
    Scale(f64), // Multiplicative factor around neutral (e.g., --wb-temp-scale 1.05)
    Clear,      // Reset field back to None (neutral/unmodified)
}

pub enum AutoOp {
    AutoLevel { target_clip_pct: Option<f64> },
    AutoWb,
    AutoHorizon { max_deg: Option<f64> },
    AutoCrop { aspect: Option<(u32, u32)> },
}

pub struct EditPatch {
    pub ev: Option<ScalarOp>,
    pub wb_temp_k: Option<ScalarOp>,
    pub wb_tint: Option<ScalarOp>,
    pub contrast: Option<ScalarOp>,
    pub highlights: Option<ScalarOp>,
    pub shadows: Option<ScalarOp>,
    pub whites: Option<ScalarOp>,
    pub blacks: Option<ScalarOp>,
    pub clarity: Option<ScalarOp>,
    pub vibrance: Option<ScalarOp>,
    pub saturation: Option<ScalarOp>,
    pub rotation_deg: Option<ScalarOp>,
    pub crop: Option<PatchValue<CropRect>>,
    pub tone_curve: Option<PatchValue<Vec<CurvePoint>>>,
    pub look_profile_id: Option<PatchValue<String>>,
    pub style_profile_ref: Option<PatchValue<StyleProfileRef>>,
    pub lut_ref: Option<PatchValue<LutRef>>,
    pub detail: Option<DetailPatch>,
    pub color: Option<ColorPatch>,
    pub geometry: Option<GeometryPatch>,
    pub auto_ops: Vec<AutoOp>,
}
```

#### Resolution, Clamping, `libimg_ops::EditDelta` Mapping, & `EditDelta.extra` Rules

1. **Resolution Order:** For each targeted `(asset_id, variant_id)`:
   - Start from the current resolved `Variant.edit_delta` (or `EditDelta::default()` for a new variant).
   - Apply `AutoOp` estimators first (reading Tier-1 linear proxy stats via `libimg`, never mutating pixels) when `--auto-level` / `--auto-wb` / `--auto-horizon` are combined with manual trims.
   - Apply `ScalarOp::{Set, Add, Scale, Clear}` with neutral defaults (`0.0` for deltas, `5500.0 K` fallback only if `wb_temp_k` is relative on a RAW lacking EXIF As-Shot WB, otherwise resolved relative to camera As-Shot WB!).
   - Clamp all resulting parameters to safe domain bounds (`ev_delta` in `-8.0..=8.0`, `wb_temp_k` in `1800.0..=50000.0` for absolute Kelvin mode or `-5000.0..=5000.0` when tracked via an explicit relative-WB mode on imported non-RAWs per `model.rs:731`, `wb_tint` in `-150.0..=150.0`, tone/presence sliders in `-100.0..=100.0`, `rotation_deg` in `-45.0..=45.0` after 90-degree orientation normalization) and record any clamped fields in the per-asset report.
2. **Conversion from `libimg_ops::EditDelta` (`SolveResult.delta`) to `mudroom_catalog::EditDelta`:**
   - Note the schema distinction: `libimg_ops::EditDelta` (`libimg-ops/src/look.rs`) is an 8-field `f32` OKLab/solver delta (`ev_delta`, `wb_temp_delta`, `wb_tint_delta`, `black_lift`, `shadow_lift`, `highlight_protect` where positive pulls highlights *down*, `contrast_delta`, `chroma_scale` where `1.0` = identity), whereas `mudroom_catalog::EditDelta` (`crates/mudroom-catalog/src/model.rs`) stores `Option<f64>` fields (`wb_temp_k`, `highlights`, `shadows`, `blacks`, `contrast`, `saturation`, ...).
   - Mudroom converts `libimg_ops::EditDelta` deterministically: `wb_temp_delta` adds to the asset's EXIF As-Shot Kelvin (or populates relative `wb_temp_k` for non-RAWs without Kelvin WB), `highlight_protect` inverts sign into `highlights` (`highlights = -highlight_protect * 100.0`), `chroma_scale` maps `(chroma_scale - 1.0) * 100.0` into `saturation`/`vibrance`, and the exact lossless solver output + `SolveResult` diagnostics persist in `EditDelta.extra["mudroom.look_solve_v1"]` (`{ solver_delta, residual_l, residual_c, wb_confidence, status }`).
   - Evaluation order matches [`architecture.md`](architecture.md) §2 Step 3: solver pre-normalization / base `EditDelta` adjustments run *before* the `LookProfile` creative transform / `.cube` 3D LUT (`apply_look_profile_rgba_f32`), refining the short note on `model.rs:836`.
3. **Extended Recipe Storage in `EditDelta.extra` (Backward-Compatible):**
   - Existing `EditDelta` top-level fields remain untouched for full compatibility with [`adapters.md`](adapters.md) and existing `.xmp` sidecars.
   - `EditDelta.rotation_deg` (`model.rs:766`) is Mudroom's canonical straighten angle (`CropRect.angle_deg` is synced from `rotation_deg` only at the Lightroom adapter boundary, preventing double-rotation).
   - Extended `StyleProfile`, `.cube` 3D LUT, `GeometryTransform` keystone/distortion, sharpen/grain/denoise, `R/G/B` point curves (since `EditDelta.tone_curve: Vec<CurvePoint>` is 1D `{ x, y }` only), and selective HSL/OKLCH curve parameters serialize under versioned namespaced keys in `EditDelta.extra`:
     - `mudroom.style_v1`: `{ profile_id, blake3, adaptive_mode, strength }`
     - `mudroom.lut_v1`: `{ blake3, path_hint, intensity, domain_min, domain_max }`
     - `mudroom.geometry_v1`: `{ k1, k2, keystone_h, keystone_v, auto_crop }`
     - `mudroom.detail_v1`: `{ sharpen_amount, sharpen_radius, sharpen_masking, grain_amount, grain_size, grain_seed, denoise_luma, denoise_chroma }` *(note: `denoise_luma`/`denoise_chroma` are proposed Mudroom/future controls separate from `StyleProfile` Stages 5–6)*
     - `mudroom.color_v1`: `{ hsl_bands, split_tone, oklch_curves, rgb_curves }`
     - `mudroom.look_solve_v1`: `{ solver_delta, residual_l, residual_c, wb_confidence, status }`
4. **Foreign Passthrough Preservation:** Updating `EditDelta` via `mud edit` NEVER deletes `Variant.foreign_passthrough` (`crs`, `darktable`, `cos`) or unmapped `.xmp` XML subtrees (`crates/mudroom-catalog/src/xmp.rs`).

### 3.3 Virtual Copies (`--variant`) Semantics

Mudroom represents non-destructive variations on one `blake3` original using `Variant` (`crates/mudroom-catalog/src/model.rs:827`):

- **`--variant <id>` (target existing or fork on creation with `--fork-from <src>`):**
  - Default when omitted: `"master"` (`is_master: true`).
  - `--variant vc-bw --fork-from master` (or `mud edit variant create <SELECTOR> --name "B&W Print" --id vc-bw --from master`) clones `edit_delta` + `look_profile_id` from the source variant into a new non-master `Variant` (`is_master: false`) in `CatalogOp::UpsertVariant`.
  - Bulk edits with `--variant <id>` apply ONLY to that variant ID (creating it if `--fork-from <src>` is supplied; failing fast with a clear diagnostic if missing without `--fork-from`).
  - Multi-variant targeting (`--variant "*"` or `--all-variants`) updates every active variant on matched assets when performing global lens/horizon fixes.

### 3.4 Atomic CRDT `batch_id` Grouping & Single-Op `undo-batch`

Applying an edit across 500 photos emits 500 per-asset `CatalogOp::UpsertVariant` mutations. Without explicit grouping, undoing a bad bulk pass would require 500 fragile manual rollbacks and could interleave with concurrent edits from another checkout or background pipeline pass.

Mudroom solves this with **CRDT Batch Envelopes + Inverse Compensation**:

```rust
pub struct BatchId(String); // e.g. "b_01J..." (ULID / HLC-prefixed unique ID)

pub struct BatchMeta {
    pub batch_id: BatchId,
    pub actor_id: ActorId,
    pub created_wall_ms: i64,
    pub command: String,          // e.g. "mud edit apply \"flag:pick\" --ev-rel +0.35"
    pub query: Option<String>,
    pub target_variant: Option<String>,
    pub reverted_batch_id: Option<BatchId>, // Set when this batch is an undo of an earlier batch
    pub target_count: usize,
}
```

#### CRDT & Undo Invariants

1. **Non-Breaking `CatalogEvent` Extension:** `CatalogEvent` (`crates/mudroom-catalog/src/crdt.rs:1276`) gains `#[serde(default, skip_serializing_if = "Option::is_none")] pub batch_id: Option<BatchId>`, plus a struct variant `CatalogOp::RecordBatchMeta { meta: BatchMeta }` (matching every existing `CatalogOp` variant and avoiding any top-level `"batch_id"` collision under `#[serde(flatten)]`). Old `CatalogEvent` entries without `batch_id` deserialize identically.
2. **Whole-Struct `VariantCrdt.edit_delta` & `UpsertVariant` Safety:**
   - Because `VariantCrdt.edit_delta` (`crates/mudroom-catalog/src/crdt.rs:330`) is a whole-struct `LwwRegister<EditDelta>`, each batch computes and writes the full resolved `EditDelta` per `(asset_id, variant_id)`.
   - Because `CatalogOp::UpsertVariant` (`crdt.rs`) re-stamps `asset.active = true` and merges all keys present in `variant.foreign_passthrough`, `mud edit` and `undo-batch` MUST: (a) emit `foreign_passthrough: BTreeMap::new()` in `UpsertVariant` (reserving `SetVariantForeignPassthrough` for foreign passthrough changes) so edits/undos never overwrite newer `SetVariantForeignPassthrough` tombstones, and (b) treat a subsequently deleted/tombstoned asset (`active == false`) or variant as a conflict during `undo-batch` rather than silently resurrecting it.
3. **All-or-Nothing Local Commit & Cross-Checkout Batch History:**
   - `crdt.rs` and `store.rs` currently append single events; `[P1]` adds an atomic multi-event shard append (`events/*.ndjson` + `.mudroom.batches.ndjson` or `RecordBatchMeta` replay) paired with a SQLite transaction (`BEGIN IMMEDIATE`). `events/*.ndjson` remains authoritative if the disposable SQLite cache update fails afterward.
   - Before writing any `CatalogOp` during a bulk run, Mudroom validates every computed `EditDelta`. If `--fail-fast` triggers on a hard I/O or decode error before commit, **zero** catalog mutations are appended.
   - If `--best-effort` is explicitly requested, only valid updated assets commit under `batch_id` and failed items are listed in `BatchEditReport.failed`.
   - Replicating `RecordBatchMeta` (with pre-batch prior states in `.mudroom.batches.ndjson` or deterministic replay from `CanonicalCatalogSnapshot` + `events/*.ndjson`) allows any synced checkout to run `undo-batch`.
4. **Commutative `undo-batch` (Never Delete History):**
   - Because CRDT event logs are append-only and HLC-ordered, `mud edit undo --batch <batch_id>` (alias `undo-batch`) **never rewrites or truncates `events/*.ndjson`**.
   - Instead, it creates a *new* compensating batch (`undo_batch_id`, with `reverted_batch_id = Some(batch_id)`) stamped with fresh `HlcTimestamp`s that restores each `(asset_id, variant_id)`'s recorded pre-batch `Variant` state (or tombstones newly created virtual copies via `CatalogOp::RemoveVariant`).
   - **Conflict-aware safety check:** If an asset's variant was modified *after* `batch_id` by a *later* batch or manual slider edit (or tombstoned), `undo-batch` flags those conflicted assets under `--on-conflict <abort|skip|force>` (`ConflictPolicy::{Abort, Skip, Force}`, defaulting to `abort`) so newer manual hero tweaks are never silently blown away.
   - **Redo:** Because the compensating undo batch is itself a normal `batch_id`, running `mud edit undo --batch <undo_batch_id>` cleanly re-applies the original batch!

---

## 4. Bounded Parallel Execution, Scene Clustering, & Outlier Visual-Loop Triage

### 4.1 Bounded `rayon` + `tokio` Execution & `FgGuard` / `ResourceBudget`

Bulk editing spans I/O (reading proxies, catalog queries, `.xmp` atomic writes) and CPU/GPU compute (`SmartRAW` proxy decode, `solve_look_profile`, `develop_raw_with_style`, `compose_contact_sheet`). Mudroom separates them strictly:

1. **Async Control Plane (`tokio`):** Resolves `SEARCH_DSL` targets, streams `.xmp` / sidecar writes, updates SQLite/Postgres projections, and emits `--ndjson` progress events.
2. **Bounded Compute Pool (`rayon`):** Fixed worker count derived from `TransportConfig::threads` (`crates/mudroom-core/src/schema.rs:155`, capped by `ResourcePreset::{Quiet => 2, Balanced => min(cores, 16), Ludicrous => 16}` unless overridden by `--threads`), partitioning `max_ram_bytes` across active workers (`max_ram_bytes / threads` or a shared slab allocator) with each worker enforcing `libimg_core::ResourceBudget` (RAM ceiling, pixel-dimension caps, and bounded metadata limits).
3. **`FgGuard` Foreground Yielding:**
   - All bulk compute reads cached **Tier-1 proxies (`512–2048 px`)** from `libimg-store` (`ImageStore` / `TileSource`) using `IdleSyncPolicy` + `FgGuard` (`libimg-store`), with transport/blob fetches queued at `libimg_io::SlabPriority::Bulk`.
   - Whenever the interactive Mudroom UI loupe or viewport requests a Tier-2 `1:1` / `2:1` ROI decode or slider drag render (`libimg_io::SlabPriority::Priority` for transport + active `FgGuard` RAII guard), `FgGuard` pauses further background proxy dispatches immediately (typically `< 2 ms` yield latency) until the foreground frame finishes.
   - Full-resolution RAW unpack/demosaic NEVER runs during bulk edit planning/solving; it runs only on explicit `--full-res` verification or when **`mud io export` / `mud io publish` / `mud io book`** renders final deliverables.

### 4.2 Scene/Burst Clustering + Contact-Sheet Review + Outlier-Only Triage

Following [`architecture.md`](architecture.md) §2 Step 3's 4-tier workflow, Mudroom avoids both naive "copy identical slider values across changing light" and expensive "send 1,000 full images to an LLM":

1. **Tier 1 — Parallel Deterministic Pass:**
   - Execute `solve_look_profile` / `develop_raw_with_style` across all selected targets over Tier-1 proxies, capturing per-asset `SolveResult`, `HeadroomStats` (`luma_p01..luma_p999`, `peak_p95..peak_max`, `clipped_fraction`, `over_unit_fraction`, `valid_pixels`), `StyleApplyReport`, `compute_cull_telemetry` (shadow crush %, sharpness, pHash), EXIF (`capture_time`, As-Shot WB), and Mudroom-side `estimated_tilt_deg`.
2. **Tier 2 — Scene / Burst Clustering (`~15–30` clusters per shoot):**
   - Group selected frames using (a) EXIF `capture_time` gaps (`--cluster-gap 120s` default), (b) `PairKey.kind` (`PairKind::{Burst, Bracket, RawJpeg}`, `crates/mudroom-catalog/src/model.rs:533`), (c) `(camera_model, lens)` tuples, and (d) `pHash` / `luma_hist` similarity.
   - Apply `smooth_edit_deltas` within tight burst clusters so rapid-fire frames do not flicker exposure/WB frame-to-frame.
   - Render numbered `4×4` / `5×4` contact sheets per cluster via `libimg`'s `compose_contact_sheet` (`--contact-sheet <dir_or_file>`), letting a human or agent review an entire 300-photo shoot in ~15–20 labeled grids.
3. **Tier 3 — Outlier-Only (`Clamped` / `Outlier`) Visual-Loop Triage (~5–10% of shoot):**
   - Mudroom flags frames where `SolveResult.status` is `Clamped` or `Outlier`, OR `clipped_fraction > threshold`, shadow crush `% > threshold`, or `|estimated_tilt_deg| > threshold`.
   - Only flagged outliers are rendered into compact before/after contact strips (`384 px` cells) + `SolveResult` JSON (`OutlierReason` variants from `libimg_ops`: `degenerate_input`, `clamped_exposure`, `clamped_white_balance`, `clamped_tone`, `clamped_chroma`, `high_luminance_residual`, `high_chroma_residual`, `excessive_clipping`, `extreme_key`, `monochrome_mismatch`, `bimodal_mixed_lighting`, plus proposed Mudroom triage codes `horizon_tilt` and `shadow_clip`) and surfaced to `mud edit batch inspect --outliers-only` / UI **Agent Outliers** queue / agent visual-review loop.
4. **Tier 4 — Non-Destructive Persist & `mud io` Delivery Handoff:**
   - Approved batch edits commit atomically to CRDT `events/*.ndjson` + SQLite/Postgres cache + `.xmp` sidecars; final full-res rendering and publishing hand off cleanly to **`mud io export` / `mud io publish` / `mud io book`**.

---

## 5. Human- and Agent-Native CLI & JSON/NDJSON Contract

`mud edit` is designed so **humans** get crisp, predictable commands with safe dry-run previews and **coding/vision agents** get deterministic, schema-versioned machine output without scraping ANSI tables.

### 5.1 Command Grammar (`mud edit <subcommand>`)

| Subcommand | Purpose | Key Flags & Arguments |
| :--- | :--- | :--- |
| `mud edit apply "<SEARCH_DSL>"` | Apply absolute/relative `EditPatch` params, `--auto-*`, or `--lut` across query matches. | `--ev`, `--ev-rel`, `--wb-temp`, `--wb-temp-rel`, `--wb-tint`, `--wb-tint-rel`, `--contrast`, `--highlights`, `--shadows`, `--whites`, `--blacks`, `--clarity`, `--vibrance`, `--saturation`, `--crop`, `--rotate`, `--auto-level`, `--auto-wb`, `--auto-horizon`, `--style`, `--lut`, `--reset [FIELDS]`, `--variant`, `--fork-from` |
| `mud edit sync --from <ASSET[:VAR]> "<SEARCH_DSL>"` | Selective 1-to-N parameter sync from a hero asset/variant to query targets. | `--include <tone,wb,presence,detail,color,curve,geometry,look,all>`, `--exclude <...>`, `--mode <absolute\|relative-wb>` |
| `mud edit match-look "<SEARCH_DSL>"` | Deterministic `LookProfile` solve (`solve_look_profile`) against target look or hero asset(s). | `--from <ASSET[:VAR]\|PROFILE_ID>`, `--look-file <PATH>`, `--smooth-bursts`, `--cluster-gap <DUR>`, `--max-ev-delta`, `--max-temp-delta`, `--outliers-out <PATH>` |
| `mud edit fit-style` | Fit a 6-stage `StyleProfile` from `1..=64` aligned `(RAW, target)` pairs and register it. | `--pair <RAW:TARGET>...`, `--mode <static\|highlights-only\|scene-adaptive>`, `--dcp <PATH>`, `--out <STYLE_FILE>`, `--save-profile <ID>` |
| `mud edit variant <op>` | Manage non-destructive virtual copies (`list`, `create`, `diff`, `delete`). | `--from <VAR>`, `--name <LABEL>`, `--id <VAR_ID>` |
| `mud edit batch <op>` | Inspect past bulk batches, view outlier subsets, or render cluster contact sheets (`list`, `inspect`, `contact-sheet`). | `--batch <BATCH_ID>`, `--outliers-only`, `--grid <4x4\|5x4>`, `--out <DIR>` |
| `mud edit undo` *(alias `undo-batch`)* | Atomically revert an entire `batch_id` via compensating HLC CRDT events (or redo by undoing an undo batch). | `--batch <BATCH_ID>`, `--on-conflict <abort\|skip\|force>` |

**Boundary with `mud io` (Rendering, Export, Publish, & Books):** `mud edit` stays strictly non-destructive (mutating CRDT `Variant` / `EditDelta` recipes, `.xmp` sidecars, and proxy contact sheets only). Final pixel rendering, multi-size `srcset` fan-out, ICC soft-proofing, `MetadataPolicy` scrubbing, web galleries, and book layout compose cleanly through **`mud io export`**, **`mud io publish`**, and **`mud io book`** (consuming the same `"<SEARCH_DSL>"`, `blake3` IDs, and `--variant` recipes).

### 5.2 Universal Human + Agent Flags

- **Global `--json` (`crates/mudroom-cli/src/main.rs`) & `--agent`:**
  - `--agent` enables deterministic, schema-tagged JSON (`--json`, or compact streaming when paired with `--ndjson`), disables interactive prompts/ANSI spinners, enforces `--dry-run` unless `--confirm-batch` or `--yes` is explicitly passed on >100 targets, and automatically writes outlier contact sheets to a structured temp/output directory when `--contact-sheet` is provided.
- **`--dry-run`:** Evaluates `SEARCH_DSL`, runs Tier-1 proxy solves/clamps if needed (read-only), and emits `EditPlan` with zero CRDT/SQLite/`.xmp` mutations.
- **`--diff`:** Prints per-asset field-level before/after `EditDelta` changes (compact color diff for humans, structured `field_diffs` array in JSON).
- **`--explain`:** Emits cluster assignments, clamp reasons, `SolveResult` residuals, `FgGuard`/thread budget chosen, and why any frame was skipped or flagged `Clamped`/`Outlier`.
- **`--ndjson`:** Streams one `BatchProgressEvent` (`mudroom.batch_progress@v1`) JSON line per completed asset/cluster (ideal for long runs and UI progress bars):
  ```json
  {"schema":"mudroom.batch_progress@v1","batch_id":"b_01JGX8Z9K2M4P","done":42,"total":248,"asset_id":"a1b2c3d4...","variant_id":"master","cluster_id":"cl_01","status":"matched"}
  ```

### 5.3 Structured `EditPlan` & `BatchEditReport` Schemas

```json
{
  "schema": "mudroom.edit_plan@v1",
  "catalog_id": "cat_2026_kyoto",
  "command": "mud edit match-look \"flag:pick -tag:bw\" --from a1b2c3d4 --dry-run",
  "dry_run": true,
  "matched_assets": 248,
  "target_variant": "master",
  "clusters": [
    { "cluster_id": "cl_01", "count": 42, "start_time": "2026-12-30T07:10:00Z", "camera": "EOS R5" }
  ],
  "summary": { "would_update": 231, "unchanged": 17, "predicted_clamped": 9, "predicted_outliers": 11 },
  "items": [
    {
      "asset_id": "a1b2c3d4...",
      "variant_id": "master",
      "cluster_id": "cl_01",
      "solve_status": "matched",
      "before": { "ev_delta": 0.0, "wb_temp_k": 5400.0 },
      "after": { "ev_delta": 0.35, "wb_temp_k": 5650.0 },
      "clamped_fields": [],
      "reasons": []
    }
  ]
}
```

```json
{
  "schema": "mudroom.batch_edit_report@v1",
  "batch_id": "b_01JGX8Z9K2M4P",
  "actor_id": "cli_studio_workstation",
  "undo_command": "mud edit undo --batch b_01JGX8Z9K2M4P",
  "counts": { "matched": 248, "updated": 231, "unchanged": 17, "clamped": 9, "outlier": 11, "failed": 0 },
  "clusters": [
    { "cluster_id": "cl_01", "count": 42, "contact_sheet": "/tmp/sheets/cl_01_sheet.jpg" }
  ],
  "outliers": [
    {
      "asset_id": "f9e8d7c6...",
      "variant_id": "master",
      "status": "outlier",
      "reasons": ["bimodal_mixed_lighting", "excessive_clipping"],
      "highlight_clip_pct": 4.8,
      "residual_l": 0.14,
      "contact_strip": "/tmp/sheets/outliers_strip_01.jpg"
    }
  ],
  "failed": [],
  "xmp_synced": 231,
  "elapsed_ms": 842,
  "warnings": []
}
```
*(In `counts`, `updated + unchanged + failed == matched`, while `clamped` and `outlier` are flagged subsets of `updated`.)*

---

## 6. Comparative Survey of Major Photo Editors

Before locking Mudroom's Stock Visual Editor layout, this section surveys the **principal UI components, panel layouts, editing knobs, and workflow trade-offs** of five leading photography editors so the owner can choose and refine every piece of the Mudroom Stock Edit View.

### 6.1 Individual Software Breakdown

#### 1. Adobe Lightroom Classic (Develop Module)
- **Layout & Viewport:** Classic 4-edge studio shell — collapsible left **Navigator + Presets + Snapshots + History + Collections** column; center **Loupe** (`Fit` / `100%` / `Before|After` Y/Y split / Reference View) with top toolbar & **Filmstrip** (`Sync...` / `Auto Sync` / `Copy` / `Paste`) at bottom; fixed right **Develop Inspector** stacked vertically with **Histogram** pinned at top (interactive Exposure/Shadows/Highlights/Whites/Blacks zones + `J` clipping triangles) + tool strip (**Crop `R`**, **Healing**, **Red-Eye**, **Masking**).
- **Principal Editing Knobs:**
  - **Basic:** Profile/Treatment, WB (Eyedropper, Temp, Tint), Tone (Exposure, Contrast, Highlights, Shadows, Whites, Blacks + `Auto`), Presence (Texture, Clarity, Dehaze, Vibrance, Saturation).
  - **Tone Curve:** Parametric (Highlights/Lights/Darks/Shadows + 3 split points) and Point Curve (RGB master + Red/Green/Blue channels).
  - **HSL / Color Mixer:** Per-channel 8-hue **Hue / Saturation / Luminance** sliders + Targeted Adjustment Tool (drag directly on image) + **Point Color** (3D hue/sat/lum swatch picker).
  - **Color Grading:** 3-way **Shadows / Midtones / Highlights** color wheels + **Global** wheel + **Blending / Balance** sliders.
  - **Detail:** Sharpening (Amount, Radius, Detail, Masking with `Alt`-edge preview) + Noise Reduction (AI **Denoise** + manual Luminance/Color).
  - **Lens Corrections & Transform:** Profile CA/Distortion/Vignette, Manual defringe, **Upright** (Auto, Level, Vertical, Full, Guided 2-to-4-line perspective) + manual Vertical/Horizontal/Rotate/Aspect/Scale/Offset.
  - **Effects & Calibration:** Post-Crop Vignette (Amount/Midpoint/Roundness/Feather), Film Grain (Amount/Size/Roughness), Camera Calibration (Shadows Tint + RGB Primary Hue/Sat).
- **Strengths / Trade-offs:** Unmatched single-column discoverability and muscle memory (`Copy/Paste/Sync` checkboxes); weak keyboard speed-adjust without dragging tiny sliders, heavy modal dialogs for `Sync` & AI Denoise, and no multi-layer stack opacity/blend modes.

#### 2. Capture One
- **Layout & Viewport:** Modular **Customizable Tool Tabs** (default: Library, Tether, Exposure, Color, Lens, Details, Adjustments/Styles, Metadata, Export) where any tool card can be torn off/pinned as a floating or multi-column inspector; center **Viewer** with Proofing/Exposure Warning/Focus Mask overlays, multi-select **Compare Variant**, and bottom/side **Browser/Filmstrip**.
- **Principal Editing Knobs & Signature Workflows:**
  - **Speed-Edit (Signature Ergonomics):** Hold a single key (`Q`=Exposure, `W`=Contrast, `E`=Brightness, etc.) and drag anywhere on the canvas or scroll wheel — **zero slider hunting**, works with all panels hidden (`Tab`).
  - **Layers + Opacity + Luma Range:** Up to 16 adjustment layers per variant with per-layer master **Opacity**, **Brush / Linear / Radial / AI Subject / AI Background** masks, and **Luma Range** threshold feathering (no separate "Masking-only" parameter set — nearly every tool works inside any layer).
  - **Exposure & High Dynamic Range:** Exposure, Contrast, Brightness, Saturation + dedicated 4-way **HDR** (Highlight, Shadow, White, Black) + Levels + Luma/RGB Curves + Clarity (`Natural`/`Punch`/`Neutral`/`Classic`) + Structure.
  - **Advanced Color Editor & Skin Tone:** Pie-wedge **Color Wheel** (select arbitrary hue/sat slice -> adjust Hue/Sat/Lightness + smoothness) + dedicated **Skin Tone Uniformity** picker (pull uneven blotchy skin toward one sample hue/sat/lightness target).
  - **Adjustments Clipboard & Variants:** Fine-grained **Copy/Apply Adjustments** tree (check individual sliders across tools) and first-class **Variants** (`F2` new blank variant, `F3` clone variant) displayed side-by-side in the browser.
- **Strengths / Trade-offs:** Best-in-class tethered/pro keyboard speed (`Speed-Edit`), cleanest selective copy tree, superior skin-tone uniformity; steeper onboarding because customizable tool tabs scatter controls across many tabs.

#### 3. darktable
- **Layout & Viewport:** Darkroom view places **Pixelpipe active module stack** on the right grouped by workflow tabs (**Quick Access**, **Base/Tone**, **Color**, **Correct**, **Effects**) + collapsible **Scopes** (**Histogram**, **RGB Parade**, **Waveform**, **Vectorscope**) at top-right; left column houses **History Stack** (with `compress history stack`), **Duplicate Manager** (live thumbnails of virtual copies!), **Snapshots**, and **Color Picker**; bottom Filmstrip.
- **Principal Editing Knobs & Signature Workflows:**
  - **Explicit Pixelpipe Module Order:** Modules execute in deterministic bottom-to-top linear-RGB order (`Ctrl+Shift+drag` to reorder), eliminating mystery about whether sharpening or color balance runs before or after tone mapping.
  - **Scene-Referred vs. Display-Referred Workflow:** Linear-light grading *before* the **Display Transform** (`filmic rgb`, `sigmoid`, or `agx` tone mapper) using **Exposure**, **Tone Equalizer** (8-band EV guided-filter dodging/burning), and **Color Balance RGB** (4-way brilliance/chroma/vibrance/grading).
  - **Unified Parametric + Drawn Masks on Every Module:** Every module instance can combine drawn shapes + **parametric channel sliders** (`g`/`L`/`C`/`h`/`Jz`/`Cz`/`hz` input/output range feathering), blend modes (`multiply`, `screen`, `chromaticity`, `lab`), and **multiple instances** of the same module.
- **Strengths / Trade-offs:** Most scientifically transparent pipeline, best vectorscope/waveform scopes, and extraordinary parametric masking; overwhelming default UI (60+ modules, steep jargon curve) for rapid everyday shoots.

#### 4. Apple Photos / Photomator / Nitro
- **Layout & Viewport:** Ultra-clean dark canvas with minimal chrome — **single-column scrollable inspector** on the right (or bottom/side drawer on iPad/iOS), **Auto Enhance** magic wand at the top, collapsible accordion sections with **one-line visual preview bars** inside sliders (Light/Color thumbnails showing bright vs dark direction), and top-bar **Before/After** + **Crop** + **Info** toggles.
- **Principal Editing Knobs:**
  - **Apple Photos:** Light (Brilliance, Exposure, Highlights, Shadows, Brightness, Contrast, Black Point), Color (Saturation, Contrast, Cast), B&W (Intensity, Neutrals, Tone, Grain), Retouch, Red-Eye, White Balance, Levels, Definition, Vignette, Sharpen, Noise Reduction.
  - **Photomator / Nitro extensions:** Selective Color (6-band HSL + range), Color Balance (3-way Shadows/Midtones/Highlights), Curves, LUTs, ML Super Resolution / Denoise, and seamless **desktop ↔ mobile touch drawer parity** (horizontal knob strip + single big scrub track at the bottom on narrow screens).
- **Strengths / Trade-offs:** Fastest zero-friction UI for 80% of edits and the gold standard for **mobile/tablet touch ergonomics**; lacks deep batch/cluster sync, virtual-copy comparison grids, and pro scopes out of the box in Apple Photos.

#### 5. DxO PhotoLab & RawTherapee
- **DxO PhotoLab:**
  - **Optical Modules:** Automatic camera-body + lens database downloads correcting **lens softness** (spatially varying sharpening across center vs corners!), distortion, chromatic aberration, and vignetting automatically on open.
  - **AI DeepPRIME / XD2s:** Neural RAW-domain simultaneous demosaic + denoise (evaluated in loupe ROI preview because full-frame preview is compute-heavy).
  - **U-Point Control Points (Local Adjustments):** Drop a point on a sky or face; auto-selects pixels matching **Chroma + Luma** similarity within a radius (fast brush-free local edits, paired with Control Lines and graduated filters).
- **RawTherapee:**
  - **Dual-Tab Scientific Workbench:** Exposure, Detail (Wavelet Decomposition, Capture Sharpening, Microcontrast), Color (Lab Adjustments, Film Simulation `.png` HaldCLUTs), Transform, and RAW sensor controls (`AMaZE` / `RCD` / `Dual` demosaic selection).
  - **Partial Processing Profiles (`.pp3`):** Save/copy/paste any subset of parameters as text profiles with additive vs absolute paste mode (`Fill` vs `Preserve`).

### 6.2 Honest Comparative Matrix

| Dimension | Lightroom Classic | Capture One | darktable | Apple Photos / Photomator / Nitro | DxO PhotoLab / RawTherapee | **Mudroom Target Synthesis** |
| :--- | :--- | :--- | :--- | :--- | :--- | :--- |
| **Layout Topology** | Fixed 4-edge studio (left history/presets, center loupe, bottom filmstrip, right Develop stack) | Customizable tool tabs + tear-off cards + browser | Left history/duplicates, top-right scopes, right ordered pixelpipe modules | Single scrollable column; bottom scrub drawer on mobile (`<720px`) | Tabbed scientific/optical cards + ROI loupe preview | **Hybrid:** 5 streamlined right cards + top Scopes + bottom Filmstrip + `<720px` bottom mobile drawer |
| **Primary Viewport & Scopes** | RGB Histogram + J-clipping + Y/Y Before/After | Viewer + Exposure/Focus Warning + Compare Variant | Histogram + RGB Parade + **Waveform + Vectorscope** | Clean loupe + `M` Before/After (scopes optional) | Split loupe + ROI preview box for heavy neural denoise | **`libimg-wgpu` tiled loupe** (`1:1`/`2:1`, wipe, J-clip, `R` crop, `F` faces) + **Histogram/Waveform/Vectorscope** |
| **Tone & Color Workflow** | Display-centric Basic + Point Curve + HSL + 3-way Color Grading | Exposure + 4-way HDR + Advanced Color Editor + **Skin Tone** | Strict **scene-referred** linear pipe (`filmic`/`sigmoid` + Tone Eq + Color Balance RGB) | High-level Light (`Brilliance`) / Color / Curves / LUT | Optical lens modules + DeepPRIME / Lab + Wavelets + HaldCLUT | **Scene-linear `SmartRAW` + 6-stage `StyleProfile` + `LookProfile`** surfaced as clean `EditDelta` cards |
| **Local / Masking Model** | Separate Masking drawer (AI Subject/Sky/Person + brush/grad + intersect) | **Layers + Opacity + Luma Range** across normal tools | **Per-module parametric + drawn masks** + multiple instances | AI Subject/Sky masks (Photomator) or minimal | **U-Point** chroma/luma control points (DxO) | `[P2]` Deferred beyond core global+geometry `EditDelta` (`RegionRect` + `Auto` overlays first; U-Point/Luma layers later) |
| **Bulk Sync & Variants** | `Sync...` modal + `Auto Sync` + Virtual Copies | **Adjustments Clipboard tree** + **Variants** + Sessions | `.xmp` style apply + **Duplicate Manager** | Basic copy/paste adjustments | Partial `.pp3` profiles (additive/absolute) | **First-class:** `SEARCH_DSL` bulk CLI + **1-to-N Filmstrip Sync bar** + `batch_id` undo + `Variant` switcher |
| **Keyboard / Speed Ergonomics** | Good (`J`, `\`, `R`, `Tab`, `+`/`-` on active slider) | **Best (`Speed-Edit` hold-key + drag)** | Shortcut-mappable sliders + dynamic key-scroll | Excellent casual & touch scrubbing | Keyboard basic; mouse-heavy | **Capture-One-style `Speed-Edit` hold-key+drag** + full CLI parity |
| **Mobile / PWA Parity** | Separate Lightroom Mobile app | Separate iPad app | Desktop only | **Best-in-class shared responsive drawer** | Desktop only | **Unified TS/Web UI (`web/`, Tauri-ready across 6 targets) + Native Rust/Display-P3 Core (`mud ui --web`)** switching cleanly at `<720px` |

---

## 7. Stock Mudroom Edit View (`web/` + `mudroom-ui-core` + `/api/edit/*`)

Grounded in `web/` (unified TypeScript/JS UI over `TransportBridge`), `crates/mudroom-cli/src/ui.rs` (`/api/edit/{apply,match-look,auto-level,crop,undo-batch,preview}`), and `crates/mudroom-ui-core/src/layout.rs` (`LayoutClass`, `MOBILE_BREAKPOINT_PX = 720.0`, `TOUCH_TARGET_MIN_PX = 44.0`), Mudroom surfaces `Edit` alongside `I/O` and `Catalog` across Web, PWA, macOS, Linux, iOS, and Android:

### 7.1 Desktop & Tablet Workspace Layout (`>= 720px`)

```text
┌──────────────────────────────────────────────────────────────────────────────┐
│ Header: Mudroom [I/O] [Catalog] [Edit]        |  Batch/Undo: b_01J.. [Undo] │
├───────────────────────────────────────────────┬──────────────────────────────┤
│                                               │ Scopes (Histogram / Waveform │
│   Shared LoupeDetailView / CompareView        │         / Vectorscope)       │
│        (libimg-wgpu, LoupeHostMode::Edit)     ├──────────────────────────────┤
│   [Fit] [1:1] [2:1]  [\ Wipe] [J Clip]        │ Card 1: Tone & WB            │
│   [R Crop/Persp] [F Faces/Regions]            │ Card 2: Presence & Detail    │
│                                               │ Card 3: Color, Curve & Look  │
│   Speed-Edit HUD Pill (on hold-key+drag):     │ Card 4: Geometry & Lens      │
│   [Q] Exposure: +0.45 EV                      │ Card 5: Variants, Batch &    │
│                                               │         Agent Outliers       │
├───────────────────────────────────────────────┴──────────────────────────────┤
│ Filmstrip + 1-to-N Sync Bar:                                                 │
│ [Hero: IMG_1042] [☑ Tone ☑ WB ☐ Crop ☑ Look] -> [Sync 24 Selected] [Match]   │
│ [IMG_1040 ✓] [IMG_1041 ✓] [IMG_1042 ★] [IMG_1043 ⚠ Clamped] [IMG_1044 ! Out] │
└──────────────────────────────────────────────────────────────────────────────┘
```

### 7.2 Core Viewport, Scopes, & Filmstrip Components

1. **Shared `LoupeDetailView` / `CompareView` (`libimg-wgpu` + `libimg-store`, [`io-view.md`](io-view.md) §7.2):**
   - Renders `SmartRAW` + `EditDelta` + 6-stage `StyleProfile` inside the single shared `LoupeDetailView` (`LoupeHostMode::Edit`, never a forked canvas) via `libimg-wgpu` using `ImageStore` / `TileSource` mip pyramids (`IdleSyncPolicy` + `FgGuard` preempting background bulk work, and `libimg_io::SlabPriority::Priority` on I/O reads).
   - **Zoom & Pan:** `Fit`, `1:1` (`100%`), and `2:1` (`200%`) centered around cursor or focus peak; `±K` neighbor frame prefetch (`IdleSyncPolicy`).
   - **Overlays:**
     - **Before | After (`\`):** Instant full toggle or draggable vertical split wipe (`Original / Master` vs `Current Variant`).
     - **Clipping Warning (`J`):** Live GPU overlay coloring blown channels red (`> 0.999`) and crushed shadows blue (`< 0.001`).
     - **Geometry & Crop Overlay (`R` tap):** Interactive rule-of-thirds / golden-ratio grid, corner crop handles, outside-drag straighten wheel, and optional 4-point keystone guides mapped to `EditDelta.crop` (`CropRect`), `EditDelta.rotation_deg` (canonical angle), and `mudroom.geometry_v1`.
     - **Face / Region Overlay (`F`):** Renders `RegionRect` boxes from [`people-search.md`](people-search.md) (distinguishing `Human` solid accent vs `Auto` dashed amber) so editors can verify skin-tone protection and focus sharpness on faces without switching back to Catalog mode.
2. **Live Scopes Panel (Collapsible Top-Right):**
   - **Histogram:** RGB + Luma overlay with clickable highlight/shadow clip triangles (`pal.err` / `pal.accent` from `MudroomPalette`).
   - **Waveform:** Luma / RGB Parade column projection to inspect horizon-to-horizon exposure balance (critical for backlit/window portraits).
   - **Vectorscope:** `Cb/Cr` (`OKLab a/b`) chromatic distribution with the canonical **skin-tone indicator line**, making color-cast correction effortless.
   - Computed from the GPU proxy texture (`<= 512 px`) once per dirty edit frame (`< 1 ms`) so slider drags remain locked at 60–120 FPS.
3. **Filmstrip & 1-to-N Selective Sync / Batch Bar (Bottom):**
   - Displays filtered query/collection frames with status badges: `Matched` (`pal.ok`), `Clamped` (`pal.warn`), `Outlier` (`pal.err`), plus virtual-copy stack pills (`v2`, `vc-bw`).
   - **1-to-N Selective Sync Bar:** One click copies checked categories (`Tone`, `WB`, `Presence`, `Detail`, `Color/Curve`, `Geometry`, `LookProfile`) from the active hero to selected filmstrip items (`Sync Selected` -> atomic `batch_id`) or launches `Match Look` (`solve_look_profile`) across the selection.

### 7.3 The 5 Streamlined Collapsible Inspector Cards

Every slider uses double-click-to-reset, numeric entry on click, and right-click `"Sync This Parameter..."`:

| Card | Knobs & Controls | Grounded Backing (`EditDelta` / `StyleProfile` / `Variant`) |
| :--- | :--- | :--- |
| **1. Tone & White Balance** | **Treatment / WB:** `Auto WB`, Eyedropper, `Temp (K)`, `Tint`. **Tone:** `Auto Level`, `Exposure (EV)`, `Contrast`, `Highlights`, `Shadows`, `Whites`, `Blacks`. Headroom badge from `HeadroomStats`. | `EditDelta.wb_temp_k`, `wb_tint`, `ev_delta`, `contrast`, `highlights`, `shadows`, `whites`, `blacks` (`crates/mudroom-catalog/src/model.rs`). |
| **2. Presence & Detail** | **Presence:** `Clarity`, `Vibrance`, `Saturation`. **Detail:** `Sharpen Amount / Radius / Masking`, `Film Grain Amount / Size`, plus proposed `Denoise Luma / Chroma` *(separate from `StyleProfile` Stages 5–6)*. | `EditDelta.clarity`, `vibrance`, `saturation`; `StyleProfile` Stage 5–6 params + proposed denoise in `EditDelta.extra["mudroom.detail_v1"]`. |
| **3. Color, Curve & Look** | **Look & Style:** `LookProfile` / `StyleProfile` picker + strength slider, `.cube` 3D LUT selector (`blake3`-pinned). **Tone Curve:** Interactive Luma / R / G / B point curve. **Color Mix:** Compact 8-hue HSL/OKLCH strip + Shadows/Highlights Split-Tone. | `Variant.look_profile_id`, `EditDelta.tone_curve` (`Vec<CurvePoint>` 1D luma), `EditDelta.extra["mudroom.style_v1" \| "mudroom.lut_v1" \| "mudroom.color_v1"]` (`rgb_curves` for R/G/B). |
| **4. Geometry & Lens** | **Crop & Straighten:** Aspect presets (`Free`, `Orig`, `3:2`, `4:5`, `16:9`, `1:1`), `Auto Horizon`, `Angle (deg)`. **Perspective & Lens:** `Keystone H / V`, `Distortion k1 / k2`, `Auto Inscribed Crop` toggle (`compute_auto_crop`). | `EditDelta.crop` (`CropRect`), `EditDelta.rotation_deg` (canonical straighten angle), `GeometryTransform` params in `EditDelta.extra["mudroom.geometry_v1"]`. |
| **5. Variants, Batch & Agent Outliers** | **Variants:** Switch/fork/rename/compare `Variant` virtual copies (`master`, `vc-*`). **Foreign XMP:** Read-only passthrough indicator (`crs` / `darktable` / `cos`). **Batch History:** Recent `batch_id` pills with 1-click `Undo Batch`. **Agent Outliers:** Triage list showing `SolveResult.reasons` + `Accept` / `Tweak` / `Reset`. | `Asset.variants`, `Variant.foreign_passthrough`, proposed `BatchMeta` / `SolveResult` queue. |

### 7.4 Speed-Edit Ergonomics & `<720px` Responsive Mobile Drawer

1. **Capture-One-Style Speed-Edit (Hold-Key + Drag):**
   - Holding a Speed-Edit key and dragging horizontally on the loupe (or scrolling mouse wheel / pressing `↑`/`↓`) adjusts the corresponding `EditDelta` knob smoothly **even when the right inspector is collapsed (`Tab`)** (`R` tap toggles Crop overlay, while `R` hold+drag adjusts `rotation_deg` directly):
     - `Q` = `ev_delta` (`0.05 EV` step; `Shift+Q` = `0.01 EV` fine)
     - `W` = `wb_temp_k` (`50 K` step)
     - `E` = `wb_tint` (`1` step)
     - `C` = `contrast`, `H` = `highlights`, `S` = `shadows`
     - `A` = `clarity`, `V` = `vibrance`, `R` *(hold+drag)* = `rotation_deg` (fine horizon drag)
   - Displays a compact translucent **Speed-Edit HUD Pill** at the bottom-center of the loupe showing the parameter name, numeric delta, and live mini-bar while the key is held; releasing commits a coalesced `CatalogOp::UpsertVariant` event (never spamming 60 CRDT events per drag).
2. **Responsive `<720px` Mobile / PWA Drawer (`LayoutMode::CompactMobile`):**
   - Below `MOBILE_BREAKPOINT_PX` (`720.0`, `crates/mudroom-ui-core/src/layout.rs:5`), Mudroom switches automatically to a touch-first single-column workspace inspired by Apple Photos / Photomator / Nitro:
     - **Top 55%:** Pinned Loupe Canvas (pinch-zoom, double-tap `1:1`, two-finger tap `Before|After`, `>= 44px` (`TOUCH_TARGET_MIN_PX`) top pill bar for `Undo`, `Clip`, `Fit`).
     - **Bottom 45% Drawer:** Touch tab strip (`Adjust | Scopes | Filmstrip | Variants`). Under `Adjust`, horizontally scrollable **knob chips** (`Exp`, `Temp`, `Tint`, `Con`, `Hi`, `Sh`, `Sat`, `Crop`) select one active parameter into a full-width, `>= 44px`-tall **scrub slider track** for effortless one-thumb grading.
   - In the unified Web/Tauri UI (`web/`), heavy RAW decoding, 6-stage `StyleProfile`/`LookProfile` solves, and Display-P3 ICC JPEG/WebP/PNG preview rendering execute in native Rust (`mud ui --web` via `POST /api/edit/{apply,match-look,auto-level,crop,undo-batch,preview}`), while `<canvas>` / WebGL2-WebGPU provides 60–120 Hz local loupe pan/zoom/histogram interaction (`EditPatch` validation stays pure).

---

## 8. Rollout Phases & Non-Goals

### Rollout Phases

- **`[P0]` Bulk / Parallel `mud edit` CLI & `libimg` Workspace Wiring:**
  - Wire `rayon`, `libimg-raw`, `libimg-ops`, `libimg-store`, and `libimg-agent` into `Cargo.toml` (keeping `mudroom-core` strictly zero-I/O and `wasm32`-clean).
  - Implement `EditPatch` resolution, `SEARCH_DSL` target selection, bounded `rayon`/`tokio` execution over Tier-1 proxies (`FgGuard`/`ResourceBudget`), scene/burst clustering, `compose_contact_sheet` output, and `mud edit {apply, sync, match-look, fit-style}` with `--dry-run`, `--diff`, `--explain`, `--json`/`--agent`, and `--ndjson` (handing off rendered `libimg.dag@v1` delivery to `mud io export` / `mud io publish` / `mud io book`).
- **`[P1]` `EditDelta` CRDT `batch_id` Grouping, Atomic `undo-batch`, & Sidecar Projection:**
  - Add optional `batch_id` on `CatalogEvent` + `CatalogOp::RecordBatchMeta`, conflict-aware compensating `mud edit undo --batch <id>` (`undo-batch`), `mud edit variant`, `mud edit batch {list, inspect, contact-sheet}`, and versioned `EditDelta.extra["mudroom.*_v1"]` XMP/SQLite/Postgres persistence.
- **`[P2]` Stock Visual Editor in `mudroom-ui-core` / `mudroom-ui`:**
  - Wire `libimg-wgpu` tiled loupe rendering, `UiMode::Edit`, live Histogram/Waveform/Vectorscope scopes, Filmstrip 1-to-N selective Sync bar, the 5 collapsible inspector cards, Capture-One-style `Speed-Edit` hold-key+drag, `<720px` mobile knob drawer, and `wasm32` remote proxy parity.

### Non-Goals (For This Spec & First Implementation Wave)

- **Local brush/AI masking layers in `[P0]`/`[P1]`:** Global `EditDelta`, 6-stage `StyleProfile`, `LookProfile`, and `GeometryTransform` land first; interactive U-Point / Luma-Range layers are deferred until `[P2]`'s core loupe and 5 inspector cards are rock-solid.
- **Pixel-identical cloning of proprietary third-party RAW engines:** `crs:`, `darktable:`, and `.cos` remain lossless passthrough (`P`) + approximate core mapping (`A`) per [`adapters.md`](adapters.md).
- **Mutating original camera RAW bytes:** All edits stay strictly non-destructive in CRDT events, `.xmp` sidecars, and `Catalog` projections.
