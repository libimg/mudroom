---
title: Bidirectional Catalog & Sidecar Adapters
status: landed
summary: Six-ecosystem bidirectional adapter contract, lossless XMP sidecars, and fidelity/conversion policies.
updated: 2026-12-30
---

# Mudroom — Bidirectional Catalog & Sidecar Adapters

- **Status:** Wave 1 (`mudroom-catalog` canonical CRDT, lossless `.xmp`, adapter contract), Wave 2 (Lightroom Classic + Capture One bidirectional adapters, `ConversionPolicy`, `mud lib convert` CLI), and Wave 3A (`darktable`, `digiKam`, `Photo Mechanic`, `Apple Photos` bidirectional adapters + 6-app cross-format star-topology suite) implemented.
- **Companion document:** [`architecture.md`](architecture.md).
- **Clean-room note:** All adapters must be implemented strictly from public
  specifications (Adobe XMP Parts 1–3, IPTC Photo Metadata, MWG Guidelines,
  Apple PhotoKit public APIs), documented schemas, and black-box inspection of
  user-owned / synthetic sample catalogs and sidecars — never by copying or
  reading third-party imaging/codec source code.

## 1. Common `CatalogAdapter` Contract

Every external application integrates through one bidirectional trait in
Mudroom (outside `libimg`), translating between the external store and
Mudroom's canonical `.xmp` + collection-manifest model:

```text
External Catalog / Sidecars
   │  import(opts) -> ImportStream<CanonicalRecord, Diagnostic>
   ▼
Mudroom Canonical Model (.xmp sidecars + blake3 IDs + collections manifest)
   │  export(plan, opts) -> ExportReport { written, skipped, conflicts, warnings }
   ▼
External Catalog / Sidecars (atomic write; dry-run supported)
```

### 1.1 Universal Safety Invariants

1. **Never mutate a live external database:** Open foreign SQLite catalogs
   strictly read-only (`SQLITE_OPEN_READONLY` / snapshot copy) during import.
   Detect active lock files (e.g., `.lrcat-lock`, `.lrcat.lock`,
   `library.db.lock`) and refuse direct DB writes while the host app is open.
2. **Prefer sidecar/API export over raw DB mutation:** Default export writes
   standard `.xmp` sidecars (or invokes the official OS API such as PhotoKit).
   Direct foreign-SQLite writes are opt-in, always target a **backup-verified
   copy** (or newly generated catalog), and require an explicit `--dry-run`
   preview first.
3. **Lossless foreign-namespace passthrough:** When reading and rewriting an
   `.xmp` sidecar, preserve every unmapped XML namespace, prefix, attribute,
   and RDF subtree byte-for-byte (or canonically equivalent XML) so editing a
   rating or keyword in Mudroom **never** wipes Adobe `crs:`, `darktable:`,
   `digiKam:`, or `photomechanic:` adjustments.
4. **Never mutate original camera RAW files:** All metadata flows through
   sidecars, manifests, or the target catalog (embedded-metadata writeback for
   JPEG/TIFF/DNG is strictly opt-in).
5. **Idempotent & content-addressed:** Re-importing or re-exporting unchanged
   state is a no-op. Assets match by `blake3` digest first, falling back to
   `(normalized_rel_path, byte_len, capture_time)` when a foreign catalog does
   not store file hashes, then recording `blake3` once read.
6. **Explicit fidelity reporting:** Every mapped field carries one of three
   fidelity tiers, emitted in `ImportReport` / `ExportReport`:
   - **Lossless (`L`):** Exact semantic round-trip (e.g., 0–5 star rating,
     IPTC caption, flat/hierarchical keywords, GPS, timestamps).
   - **Approximate (`A`):** Best-effort parametric mapping (e.g., exposure EV,
     WB temp/tint, crop, tone sliders); original foreign parameters remain
     preserved untouched alongside the mapped `mudroom:` recipe, and callers
     may optionally export a **baked 16-bit TIFF/DNG** when exact visual parity
     is required.
   - **Passthrough / Unmapped (`P`):** Preserved verbatim in foreign XMP (or
     recorded as a diagnostic warning when stored only in a proprietary DB),
     never silently dropped or faked.

### 1.2 Canonical Metadata Mapping (XMP / MWG Baseline)

| Concept | Canonical XMP Field | Notes |
| :--- | :--- | :--- |
| Rating (`0..=5`, `-1` reject) | `xmp:Rating` | `-1` mapped consistently with pick/reject flag per adapter. |
| Color label | `xmp:Label` | Normalized via configurable label-set table (e.g., `Red`, `Yellow`, `Green`, `Blue`, `Purple`) + `photoshop:Urgency` where used. |
| Pick / Reject flag | `mudroom:Flag` (`pick` / `reject` / `none`) | Bridged to each app's native flag/tag/rating convention (see §2). |
| Title / Caption / Creator | `dc:title`, `dc:description`, `dc:creator` | MWG-compliant `rdf:Alt` / `rdf:Seq`. |
| Copyright / Usage | `dc:rights`, `xmpRights:Marked`, `photoshop:Credit` | Preserved across all 6 adapters. |
| Flat & hierarchical keywords | `dc:subject`, `lr:hierarchicalSubject` | Pipe-delimited (`A\|B\|C`) hierarchy; synced symmetrically. |
| IPTC location & contact | `Iptc4xmpCore:*`, `Iptc4xmpExt:*`, `photoshop:City/State/Country` | Standard IPTC Photo Metadata. |
| Capture time & GPS | `exif:DateTimeOriginal`, `xmp:CreateDate`, `exif:GPS*` | Preserve timezone offset and sub-second precision when present. |
| Orientation | `tiff:Orientation` | `1..=8`; reconciled with crop rotation. |
| Asset identity & recipe | `mudroom:Blake3`, `mudroom:LookProfileId`, `mudroom:EditDelta` | Ignored harmlessly by external apps as an unknown XMP namespace. |

## 2. Six-Application Adapter Matrix

### Summary

| Application | Primary Artifacts | Import | Export | Ratings / Labels / Keywords | Flags / Picks | Albums / Collections | Core Edits (EV, WB, Crop, Curves) |
| :--- | :--- | :---: | :---: | :---: | :---: | :---: | :---: |
| **Adobe Lightroom (Classic / Cloud / Downloader)** | `.lrcat` + `.lrdata` Smart Previews, `.lrlibrary`, Downloader/Takeout + `<stem>.xmp` (`crs:`) | DB + Packages + XMP | XMP *(+ opt-in `.lrcat` copy)* | `L` | `L` *(DB / `.lrlibrary`)* / `A` *(XMP)* | `L` *(DB / `.lrlibrary` / folders)* | `A` *(+ `P` for full `crs:`)* |
| **Photo Mechanic** | `<stem>.xmp` (+ optional PM Plus catalog) | XMP | XMP | `L` | `L` *(tagged)* | `P` *(PM Plus optional)* | `A` *(crop only)* |
| **Capture One** | `.cocatalogdb` / `.cosessiondb` (SQLite), `.cos`, `.eip`, `.xmp` | DB + `.cos` + XMP | XMP *(+ opt-in `.cos` / baked TIFF)* | `L` | `A` *(via color/tag/rating)* | `L` *(DB)* | `A` *(+ `P` for `.cos` layers)* |
| **darktable** | `library.db` + `data.db` (SQLite), `<file>.<ext>.xmp` | DB + XMP | XMP *(+ opt-in DB copy)* | `L` | `L` *(reject = `-1`)* | `L` *(tags/film rolls)* | `A` *(+ `P` for `darktable:history`)* |
| **digiKam** | `digikam4.db` (SQLite) + `<file>.<ext>.xmp` | DB + XMP | XMP *(+ opt-in DB copy)* | `L` | `L` *(PickLabel 0–3)* | `L` *(albums/tags)* | `P` *(versioned/baked)* |
| **Apple Photos** | PhotoKit (macOS/iOS) / `.photoslibrary` export + XMP | PhotoKit / export | PhotoKit / XMP + rendered | `A` *(favorite/keywords)* | `A` *(favorite/hidden)* | `L` *(albums/folders)* | `P` *(+ baked/original pair)* |

### 2.1 Adobe Lightroom (Classic `.lrcat` + `.lrdata`, Cloud `.lrlibrary`, & Downloader Trees)

- **Artifacts & Auto-Detection (`CatalogFormat::Lightroom`):**
  1. **Lightroom Classic:** `.lrcat` SQLite catalog (read-only snapshot; check
     `.lrcat-lock` / `.lrcat.lock`), adjacent `<Catalog> Smart Previews.lrdata`
     DNG caches (plus optional `root-pixels.db` opened strictly read-only), and
     `<stem>.xmp` sidecars (`crs:` Camera Raw Settings namespace; embedded XMP
     for DNG/JPEG/TIFF).
  2. **Lightroom Cloud (`.lrlibrary`):** Local `*.lrlibrary` package bundles
     (`managed catalog.mcat` / SQLite / JSON manifests + `originals/` +
     `previews/` / `smart_previews/`), checked for active lock files and opened
     strictly read-only without mutating the package.
  3. **Adobe Lightroom Downloader / Takeout Trees:** Folder + XMP trees
     (including split `Originals/` + `Settings/`/`XMP/` layouts and `crs:` XMP
     directories), auto-detected under `--from lightroom` /
     `--from lightroom-downloader` / `--from xmp`.
- **Offline Smart Previews & Surrogate Promotion:**
  - When original camera RAWs are offline on disk, `.lrdata` Smart Preview DNGs
    (indexed by `AgLibraryFile.id_global` / `Adobe_images.id_global` /
    `root-pixels.db`) and `.lrlibrary` previews attach as
    `LocationRole::SmartPreview` / `PreviewCache` (`present = true`) while
    keeping `is_surrogate = true` and `Asset::is_offline() == true`
    (`Asset::has_present_original() == false`).
  - `CaptureFingerprint` (`dhash_64`, `phash_64`, EXIF, `xmpMM:DocumentID`,
    `external_id`) is extracted from the Smart Preview / preview so later
    `ingest` / `relink` of the full RAW promotes the surrogate to its canonical
    `blake3` `AssetId` while preserving the `SmartPreview` location, `crs:`
    edits, collections, and picks.
  - All relative paths inside `.lrdata` and `.lrlibrary` manifests pass through
    `sanitize_rel_path` and root-containment validation.
- **Metadata & organization:**
  - Folder trees, static collections, collection sets, published collections
    (`AgLibraryPublishedCollection*`), stacks (`AgLibraryFolderStackImage`),
    virtual copies, and develop snapshots (`Adobe_libraryImageDevelopSnapshot`)
    are imported from `.lrcat`. Multi-rule Lua smart collections are parsed
    deterministically into `SmartPredicate` (`And`/`Or`/`Not`/rating/pick/color/
    keywords/camera/text) where supported and otherwise flagged `P` with a
    fail-closed empty predicate.
  - Downloader trees preserve folder-derived album hierarchy (`Set` containers
    for parent folders, `Album` collections for asset folders) and reconcile
    against existing catalog assets via `matching`.
  - Stars (`xmp:Rating`), color labels (`xmp:Label` using the catalog's active
    color-label set), flat/hierarchical keywords (`dc:subject`,
    `lr:hierarchicalSubject`), and IPTC fields map losslessly (`L`).
  - Pick/reject flags live in `.lrcat` (`pick = -1 | 0 | 1`) and `.lrlibrary`,
    and are not standard in Adobe's `.xmp` sidecar; export records
    `xmp:Rating = -1` only when configured, preserves `mudroom:Flag`, and
    writes native pick flags when exporting to an opt-in `.lrcat` copy.
  - Virtual copies map to Mudroom virtual-copy records (one `blake3` original,
    multiple named recipes); XMP-only export writes the master sidecar plus
    optional named snapshot entries (`crs:HasSettings` / `mudroom:Variant`).
- **Parametric edits (`A` + `P`):**
  - Map core `crs:` fields ↔ Mudroom `SmartRAW` params: `Exposure2012`,
    `Temperature`, `Tint`, `Highlights2012`, `Shadows2012`, `Whites2012`,
    `Blacks2012`, `Contrast2012`, `Saturation`, `Vibrance`, `CropTop` /
    `CropLeft` / `CropBottom` / `CropRight` / `CropAngle`, `HasCrop`, and
    `ToneCurvePV2012*`.
  - Note: `crs:` uses Adobe's Process Version curve, so mapped sliders are
    explicitly **approximate (`A`)**; AI masks, healing brushes, lens blur,
    local adjustments, and proprietary camera profiles stay untouched as
    passthrough (`P`) in `crs:`.

### 2.2 Photo Mechanic (and Photo Mechanic Plus)

- **Artifacts:** `<stem>.xmp` sidecars (primary; standard IPTC/XMP workflow)
  and optional embedded IPTC-IIM/XMP on JPEG/TIFF/DNG.
- **Metadata & organization:**
  - **100% native `.xmp` cull parity (`L`):** Star ratings (`xmp:Rating`),
    color classes (`photoshop:Urgency` `0..=8` ↔ `xmp:Label` via user-selectable
    Photo Mechanic / Lightroom color-class preset), tagged/pick state
    (`photomechanic:Tagged` + `photomechanic:ColorClass`), captions,
    structured/hierarchical keywords, and full IPTC stationery fields flow
    both ways instantaneously with zero DB import step.
  - Photo Mechanic crop (`photomechanic:Crop*` / `crs:Crop*`) maps as `A`.
  - Photo Mechanic Plus catalog collections (when present) are optional
    read-only/manifest metadata; unmapped `photomechanic:*` fields (e.g.,
    `PMVersion`, `Prefs`) remain verbatim (`P`).
- **Workflow synergy:** Because both tools treat `<stem>.xmp` as canonical,
  Mudroom's `sidecar_blake3` watcher picks up Photo Mechanic cull passes in
  real time without a manual import/export wizard.

### 2.3 Capture One

- **Artifacts:** `.cocatalogdb` (catalog) and `.cosessiondb` (session) SQLite
  databases, `CaptureOne/Settings*/<file>.cos` XML adjustment sidecars, `.eip`
  (ZIP-packaged RAW + `.cos` + ICC/LCC), and `<stem>.xmp` sidecars.
- **Metadata & organization:**
  - Import projects, groups, albums, session folders (Capture/Selects/Output/
    Trash), variants (mapped to virtual copies), stars, color tags (7-color
    Capture One palette mapped via explicit table), and hierarchical keywords.
  - Capture One has no dedicated Lightroom-style pick/reject boolean; map
    `Selects` / green-or-configured color tag or `mudroom:Flag` explicitly
    (`A`, configurable, never ambiguous).
  - For `.eip` archives, inspect strictly as bounded ZIP containers (rejecting
    path traversal and zip bombs) and compute `blake3` over the inner original
    RAW bytes so packed and unpacked copies share one identity.
- **Parametric edits (`A` + `P`):**
  - Import core exposure, Kelvin/tint WB, contrast, brightness, saturation,
    highlight/shadow recovery, and crop/rotation from `.cos` into approximate
    `SmartRAW` params (`A`).
  - Export writes `<stem>.xmp` by default (compatible with Capture One's
    "Load Metadata" / "Full Sync" XMP setting) and keeps `.cos` files (layers,
    masks, styles, LCC, film curves) completely untouched (`P`), with optional
    baked 16-bit TIFF export for exact visual transfer.

### 2.4 darktable

- **Artifacts:** `library.db` and `data.db` (SQLite; check `.lock` files) and
  **full-filename** sidecars `<file>.<ext>.xmp` (e.g., `IMG_0001.CR3.xmp`,
  plus `<file>_01.<ext>.xmp` for duplicate/virtual-copy versions).
- **Sidecar naming bridge:** Mudroom explicitly maps between `<stem>.xmp`
  (Lightroom/Photo Mechanic/Capture One convention) and `<file>.<ext>.xmp`
  (darktable/digiKam convention), handling `RAW + JPEG` same-stem pairs
  without collision!
- **Metadata & organization:**
  - Stars (`xmp:Rating` `0..=5`), reject (`xmp:Rating = -1`, `L`), multi-color
    labels (`darktable:colorlabels` `rdf:Seq` of `0..=4` — note darktable
    allows *multiple* simultaneous color labels, so preserve the full sequence
    in `darktable:colorlabels` while mapping the primary label to `xmp:Label`),
    hierarchical tags (`lr:hierarchicalSubject` + `dc:subject`, stripping or
    namespacing internal `darktable|*` tags), film rolls, and duplicate
    versions (`_NN` sidecars ↔ virtual copies).
- **Parametric edits (`A` + `P`):**
  - `darktable:history` stores versioned, module-specific binary-encoded
    (hex/base64) `iop` parameters. Preserve `darktable:history`,
    `darktable:history_end`, `darktable:masks_history`, and
    `darktable:iop_order*` **verbatim (`P`)** on round-trip.
  - Map only publicly documented/stable core fields (e.g., `exposure` EV,
    crop bounds, basic WB when readable from black-box-verified XMP schema) as
    `A`; never emit guessed binary `iop` blobs back into `darktable:history`.

### 2.5 digiKam

- **Artifacts:** `digikam4.db` (SQLite; optional separate `thumbnails-*.db` and
  `recognition.db` are ignored/not required) and `<file>.<ext>.xmp` (or
  `<stem>.xmp` per digiKam's configurable sidecar mode).
- **Metadata & organization:**
  - Physical album roots/albums, hierarchical tag trees (`digiKam:TagsList`
    slash-delimited `A/B/C` ↔ `lr:hierarchicalSubject` pipe-delimited `A|B|C`,
    `L`), captions/titles (multi-language `rdf:Alt`), ratings (`xmp:Rating`),
    color labels (`digiKam:ColorLabel` `0..=9` mapped via explicit table), and
    pick labels (`digiKam:PickLabel`: `0 = none`, `1 = rejected`,
    `2 = pending`, `3 = accepted` ↔ `mudroom:Flag`, preserving `pending`
    losslessly in `digiKam:PickLabel` and `mudroom:Flag`).
  - Optional MWG face/region rectangles (`mwg-rs:Regions`) pass through
    losslessly (`P` / `L` when preserved in XMP).
- **Edits (`P`):** digiKam primarily stores non-destructive history as
  versioned derived files (`digiKam:ImageHistory` XML) rather than a shared
  parametric RAW recipe; preserve `digiKam:ImageHistory` verbatim (`P`) and
  link derived outputs to their original `blake3` parent when present.

### 2.6 Apple Photos

- **Artifacts:**
  - **macOS / iOS (preferred):** Official **PhotoKit** (`PHPhotoLibrary` /
    `PHAsset` / `PHAssetResource`) API via a thin platform helper.
  - **Cross-platform / offline:** User-exported "Unmodified Originals + XMP"
    bundles (and read-only inspection of exported `.photoslibrary` packages;
    **never** write directly into a `.photoslibrary` internal SQLite database,
    as its schema is private and managed by `photolibraryd` / iCloud Photos).
- **Metadata & organization:**
  - Albums and folder hierarchies (`L` via PhotoKit; manifest on offline
    export), titles, captions/descriptions, flat keywords (`dc:subject`),
    creation date, timezone, and GPS (`L`).
  - Apple Photos has **no** native 1–5 star rating or color label: map
    `isFavorite` ↔ `pick` (or configurable `rating >= 4` on export) and
    `isHidden` ↔ configurable `reject`/hidden attribute (`A`), and optionally
    mirror stars/labels as round-trippable keywords (e.g., `mudroom:rating=5`,
    opt-in) while keeping exact values in `.xmp` sidecars.
  - Live Photos (still + paired `.mov`), bursts, and `RAW + JPEG` pairs remain
    linked as companion resources; original and adjusted/rendered resources are
    kept distinct.
- **Edits (`P`):** Apple Photos adjustment envelopes (`AAE` / `PHAdjustmentData`)
  are opaque/proprietary. Import both the unmodified original (for `blake3`
  identity and `libimg` editing) and, optionally, the rendered preview/output;
  preserve `.aae` files untouched (`P`). Export sends unmodified originals +
  optional rendered 16-bit TIFF/JPEG/HEIF/PNG (via PhotoKit or folder + XMP).

## 3. Sidecar Naming, Color-Label & Conflict Edge Cases

1. **`<stem>.xmp` vs. `<file>.<ext>.xmp`:** Default to `<stem>.xmp` for single
   RAWs and `<file>.<ext>.xmp` when exporting to darktable/digiKam or when a
   `RAW + JPEG` pair shares a stem with divergent metadata. On import, check
   both; if both exist and differ, report a conflict rather than silently
   picking one.
2. **Color-label vocabularies:** Lightroom, Photo Mechanic, Capture One,
   darktable, and digiKam use different numeric codes and localized strings.
   Every adapter ships a versioned, user-overridable TOML mapping table and
   preserves the source app's raw tag on passthrough.
3. **Hierarchical keyword delimiters:** Normalize `|` (`lr:hierarchicalSubject`)
   and `/` (`digiKam:TagsList`) cleanly; escape or warn when a literal keyword
   contains the target delimiter.
4. **Duplicate / moved originals:** Reconcile by `blake3` so importing the same
   shoot from both Photo Mechanic sidecars and a Lightroom `.lrcat` merges into
   one asset record instead of creating duplicates.
5. **XMP parser safety:** Enforce `ResourceBudget::max_metadata_bytes`, reject
   DTDs/external entities (XXE) and deeply nested RDF bombs, and preserve
   UTF-8 encoding and XML comments/processing instructions (`<?xpacket ...?>`).

## Judgment Calls & Conversion Policy

Because no two photo-catalog ecosystems share identical data models, star-topology conversion (`Source -> Mudroom Canonical -> Target`) requires explicit, repeatable semantic judgment calls. Mudroom models these defaults in `mudroom_catalog::ConversionPolicy`, documents them here for humans and agents, and emits active policy decisions inside every machine-readable `ConversionReport` (`policy` + `judgment_calls`).

### 1. Pick / Reject Flags Across Applications
- **The mismatch:**
  - **Lightroom Classic** stores pick/reject in `.lrcat` (`Adobe_images.pick`: `1 = pick`, `-1 = reject`, `0 = unflagged`), which is **not** part of Adobe's standard XMP schema.
  - **darktable** encodes reject as `xmp:Rating = -1` (overloading the star-rating field) and has no separate pick boolean.
  - **digiKam** uses a 4-state `digiKam:PickLabel` (`0 = none`, `1 = rejected`, `2 = pending`, `3 = accepted`).
  - **Capture One** has no dedicated pick/reject boolean; photographers typically sort into the Session `Selects` / `Trash` folders or assign the Green (`4`) / Red (`1`) color tag.
- **Default judgment call (`PickRejectPolicy::PreserveCanonicalFlag` + `CaptureOnePickMapping::SelectsAndGreenColorTag`):**
  1. Canonical stores `mudroom:Flag` (`pick | reject | none`) independently from `xmp:Rating` (`-1..=5`).
  2. **Lightroom import:** `.lrcat` `pick` maps losslessly (`L`) to `Flag::Pick` / `Flag::Reject` / `Flag::None`. **Lightroom XMP export:** writes `mudroom:Flag` without clobbering `xmp:Rating` unless `PickRejectPolicy::MirrorRejectToNegativeRating` is enabled; opt-in `.lrcat` DB-copy export writes `Adobe_images.pick` directly (`L`).
  3. **Capture One import:** if `mudroom:Flag` is `None`, Session `Selects` folder membership or Green color tag (`4`) maps to `Flag::Pick` (`A`) and Session `Trash` folder maps to `Flag::Reject` (`A`), leaving the underlying `ColorLabel` (`Green`) and folder `LocationBinding` intact. Callers can restrict this via `CaptureOnePickMapping::SelectsFolderOnly` or `CaptureOnePickMapping::ExplicitFlagOnly`.
  4. **darktable / digiKam (Wave 3):** `xmp:Rating == -1` maps to `Flag::Reject`, and `digiKam:PickLabel` preserves `pending` losslessly via `digiKam:PickLabel` passthrough + `mudroom:Flag`.

### 2. Color Labels & Multi-Color Vocabularies
- **The mismatch:** Lightroom Classic uses a 5-color vocabulary (`Red`, `Yellow`, `Green`, `Blue`, `Purple` in `xmp:Label`); Capture One uses a 7-color numeric palette (`0 = None`, `1 = Red`, `2 = Orange`, `3 = Yellow`, `4 = Green`, `5 = Blue`, `6 = Pink`, `7 = Purple`); Photo Mechanic encodes 0–8 color classes in `photoshop:Urgency` alongside `xmp:Label`; darktable allows **multiple simultaneous** color labels in `darktable:colorlabels`.
- **Default judgment call (`ColorLabelPolicy::CanonicalVocabulary`):**
  1. Canonical `ColorLabel` preserves standard names (`Red`, `Orange`, `Yellow`, `Green`, `Blue`, `Pink`, `Purple`) case-preservingly with case-insensitive `canonical_key()` comparison.
  2. **Capture One ↔ Canonical:** all 7 numeric codes (`1..=7`) map losslessly (`L`) to canonical `ColorLabel` names.
  3. **Capture One → Lightroom (`StrictFiveColor` option vs `CanonicalVocabulary`):** under default `CanonicalVocabulary`, `Orange` and `Pink` pass through in `xmp:Label` with an explicit `Approximate` diagnostic warning that Lightroom's default 5-color set will display them as custom/unmapped labels unless `ColorLabelPolicy::StrictFiveColor` is selected (which deterministically maps `Orange -> Yellow` and `Pink -> Purple` and records the mapping in `ConversionReport`).
  4. **Multi-color / Urgency targets:** single `xmp:Label` holds the primary label while `darktable:colorlabels` and `photoshop:Urgency` are preserved verbatim (`Passthrough`) in foreign XMP.

### 3. Physical Folders / Sessions / Film Rolls vs. Collections
- **The mismatch:** Filesystem folders (and Lightroom `AgLibraryFolder` / Capture One Session `Capture`, `Selects`, `Output`, `Trash` directories / darktable Film Rolls) describe **where bytes live on a specific volume**, whereas Albums, Collection Sets, Capture One Projects/Groups, and Smart Collections describe **logical curation**. Moreover, one `blake3` asset may have replicas at different paths across NVMe, NAS, and cloud endpoints.
- **Default judgment call (`FolderCollectionPolicy::SeparateLocationsAndCollections`):**
  1. Physical directories map to `LocationBinding` (`endpoint_uri`, `rel_path`, `present`) rather than conflating storage paths with logical albums.
  2. Logical hierarchy maps to `Collection` (`CollectionRole::Set` for Lightroom Collection Sets, `Project`/`Group` for Capture One containers, `Album` for static albums, `SmartAlbum` for matched predicates; unmatched smart queries emit `FidelityTier::Passthrough`).
  3. Capture One Session special folders (`Capture`, `Selects`, `Output`, `Trash`) always populate `LocationBinding` and additionally drive `Selects`/`Trash` culling inference per `CaptureOnePickMapping`; callers wanting folders mirrored as virtual `CollectionRole::Set` nodes can opt into `FolderCollectionPolicy::MirrorFoldersAsCollections`.

### 4. Virtual Copies / Variants (`base_asset_blake3 + variant_id`) vs. Flat Single-Variant XMP
- **The mismatch:** Lightroom `.lrcat` (`Adobe_images.masterImage` + `copyName`) and Capture One (`.cos`/`.cocatalogdb` variants) support multiple independent non-destructive edit variants per original RAW file. Standard single-file XMP sidecars (`<stem>.xmp`) describe only one primary recipe (`crs:*`).
- **Default judgment call (`VirtualCopyPolicy::MultiVariant`):**
  1. Mudroom groups all virtual copies / variants under the single content-addressed `AssetId` (`base_asset_blake3`), keyed by `VariantId` (`"master"` plus deterministic variant IDs).
  2. Canonical snapshots and opt-in DB exports preserve every variant losslessly (`L`).
  3. `.xmp` sidecar export writes the `master` variant's `EditDelta` to `mudroom:EditDelta` (and `crs:` when applicable) and serializes the full multi-variant array into `mudroom:Variant` JSON so Mudroom round-trips never lose virtual copies. If `VirtualCopyPolicy::FlattenMasterOnly` is chosen for strict single-variant targets, omitted non-master variants emit explicit `Passthrough` warnings in `ConversionReport`.

### 5. `<stem>.xmp` vs. `<file>.<ext>.xmp` (`RAW + JPEG` Collision Guard)
- **The mismatch:** Lightroom, Photo Mechanic, and Capture One default to `<stem>.xmp` (`IMG_0001.xmp`), whereas darktable and digiKam default to `<file>.<ext>.xmp` (`IMG_0001.CR3.xmp`). When a `RAW + JPEG` pair shares a directory and stem (`IMG_0001.CR3` + `IMG_0001.JPG`), a single `<stem>.xmp` cannot represent divergent edits or distinct `mudroom:Blake3` IDs for both files.
- **Default judgment call (`SidecarNaming::Auto` + `SidecarConflictPolicy::FailOnDivergence`):**
  1. On **import**, `resolve_sidecars_for_asset` checks both `<stem>.xmp` and `<file>.<ext>.xmp`:
     - If `<stem>.xmp` declares a `mudroom:Blake3` belonging to another asset (e.g., the paired JPEG), the RAW resolves cleanly to `<file>.<ext>.xmp`.
     - If both exist for the same asset with differing canonical fields, `SidecarConflictPolicy::FailOnDivergence` surfaces a `ConflictRecord` (never silently dropping edits) unless `PreferFileWithExt` or `PreferStem` is explicitly configured.
  2. On **export**, `SidecarNaming::Auto` defaults to `<stem>.xmp` for Lightroom/Capture One compatibility, and automatically promotes any stem-colliding asset in the same directory to `<file>.<ext>.xmp` while emitting a judgment-call diagnostic.

### 6. Parametric Edits (`Approximate`) vs. Proprietary Masks / Layers / History (`Passthrough`)
- **The mismatch:** Exposure EV, WB Kelvin/tint, tone sliders, saturation/vibrance, crop, straightening, and 1D tone curves use app-specific color science and process versions (e.g., Adobe Process Version 2012 `crs:*` vs Capture One Film Standard `.cos` engine vs darktable scene-referred `iop` modules), while AI masks, healing/clone layers, `.comask` bitmaps, lens cast calibrations (`.lcc`), and `darktable:history` blobs have no cross-vendor equivalent.
- **Default judgment call (`ParametricEditPolicy::MapCoreApproximateAndPreservePassthrough`):**
  1. Core global adjustments map to/from Mudroom `EditDelta` and are **always** tagged `FidelityTier::Approximate` in `ConversionReport` — never falsely claimed `Lossless`.
  2. Proprietary/unmapped structures (`.cos` layers/styles/LCC, `crs:` AI masks/local gradients, `darktable:history`, unmatched `.lrcat` smart collections) are preserved verbatim (`FidelityTier::Passthrough`) in `Variant.foreign_passthrough` and `XmpSidecar` foreign XML/subtrees so round-tripping back to the origin app never destroys work.
  3. **Live lock-file & `.eip` safety invariants:** Foreign SQLite catalogs open strictly `SQLITE_OPEN_READ_ONLY` and fail closed if `.lrcat-lock`, `.lrcat.lock`, `.lock`, or dirty `-wal` locks are present unless `--ignore-locks` (snapshot read-only override) is passed. Capture One `.eip` containers are inspected via `libimg-io`'s bounded `inspect_zip_*` span validator before hashing inner RAW bytes (`blake3`), rejecting path traversal, symlinks, overlap bombs, and ratio bombs.

### 7. darktable Multi-Color Labels, `_NN` Duplicate Sidecars, & Verbatim `history`
- **The mismatch:** darktable supports multiple simultaneous color labels (`darktable:colorlabels` `rdf:Seq` of `0=Red`, `1=Yellow`, `2=Green`, `3=Blue`, `4=Purple`), appends `_NN` before the extension on duplicate virtual-copy sidecars (`IMG_0001_01.CR3.xmp`), stores internal operational tags under `darktable|*`, and encodes module state as binary/hex `darktable:history` + `darktable:iop_order*` blobs.
- **Default judgment call:**
  1. **Multi-color collapse:** Preserve all `0..=4` codes in `Variant.foreign_passthrough["darktable_colorlabels"]` and `<darktable:colorlabels>`, map the primary (first) label to `xmp:Label`, and emit an `Approximate` diagnostic whenever `len > 1`.
  2. **`_NN` duplicate sidecars:** On import, `<stem>_NN.<ext>.xmp` attaches as virtual copy `VariantId("dt-vNN")` on the master asset (`<stem>.<ext>`) whenever `<stem>_NN.<ext>` is not an independent physical file on disk; on export, non-master variants emit `<stem>_NN.<ext>.xmp` when `VirtualCopyPolicy::MultiVariant` is active.
  3. **`darktable|*` & `darktable:history`:** Strip internal `darktable|*` tags from canonical `AssetMetadata.tags` (preserving them in passthrough for darktable round-trips), and preserve `darktable:history`, `darktable:masks_history`, and `darktable:iop_order*` verbatim (`FidelityTier::Passthrough`), never synthesizing binary `iop` blobs.

### 8. digiKam 4-State `PickLabel` & 10-State `ColorLabel`
- **The mismatch:** `digiKam:PickLabel` has 4 states (`0 = none`, `1 = rejected`, `2 = pending`, `3 = accepted`) whereas canonical `Flag` has 3 states (`none`, `pick`, `reject`), and `digiKam:ColorLabel` encodes `0..=9` (`0 = None`, `1 = Red`, `2 = Orange`, `3 = Yellow`, `4 = Green`, `5 = Blue`, `6 = Magenta`, `7 = Gray`, `8 = Black`, `9 = White`).
- **Default judgment call:**
  1. `PickLabel = 1 -> Flag::Reject`, `3 -> Flag::Pick`, `0 -> Flag::None`, and `2 (pending) -> Flag::None` with an `Approximate` diagnostic while preserving `"2"` losslessly in `Variant.foreign_passthrough["digikam_pick_label"]` and restoring `digiKam:PickLabel="2"` on export back to digiKam.
  2. `digiKam:TagsList` (`A/B/C`) converts losslessly (`L`) to/from canonical pipe-delimited `TagPath` (`A|B|C`); physical `AlbumRoots`/`Albums` paths bind to `LocationBinding` (and optionally mirror to `Collection` under `FolderCollectionPolicy::MirrorFoldersAsCollections`).

### 9. Photo Mechanic `photoshop:Urgency` (`0..=8`), `Tagged`, & `Crop*`
- **The mismatch:** Photo Mechanic operates directly on `<stem>.xmp` sidecars with `photomechanic:Tagged` (`True`/`False` boolean), `photoshop:Urgency` / `photomechanic:ColorClass` (`0..=8`), full IPTC stationery, and `photomechanic:Crop*`.
- **Default judgment call:**
  1. Explicit `0..=8` urgency table: `0 = None`, `1 = Red`, `2 = Orange`, `3 = Yellow`, `4 = Green`, `5 = Blue`, `6 = Purple`, `7 = Pink`, `8 = Gray` (synced symmetrically with `xmp:Label` subject to `ColorLabelPolicy`).
  2. `photomechanic:Tagged="True"` maps to `Flag::Pick`; `Flag::Reject` writes `Tagged="False"` + `mudroom:Flag="reject"` with an `Approximate` diagnostic because Photo Mechanic has no native reject boolean.
  3. `photomechanic:Crop*` maps as `FidelityTier::Approximate` into `EditDelta.crop`, and unmapped `photomechanic:*` attributes (`PMVersion`, `Prefs`, etc.) stay verbatim `Passthrough`.

### 10. Apple Photos Read-Only `.photoslibrary` & Export-Only Bundles
- **The mismatch:** Apple Photos manages `.photoslibrary/database/Photos.sqlite` privately under `photolibraryd`, has no native 1–5 star ratings or color labels, uses `isFavorite` / `isHidden`, and stores non-destructive edits in opaque `.aae` envelopes.
- **Default judgment call:**
  1. **Never mutate `.photoslibrary`:** `Photos.sqlite` opens strictly read-only with lock checks; `ApplePhotosAdapter::export` fails closed on `.photoslibrary` or `.sqlite` targets and exports exclusively to offline bundle directories (`apple_photos_manifest.json` + `.xmp` sidecars + preserved `.aae` files).
  2. `isFavorite` maps approximately (`A`) to/from `Flag::Pick` (or `rating >= 4` on export) and `isHidden` maps approximately (`A`) to/from `Flag::Reject`, while exact stars and color labels remain preserved in companion `.xmp` sidecars and `.aae` files pass through verbatim (`P`).

## 3. Cross-Ingest Matching, Perceptual Fingerprints, & Late Original Linking

When catalogs are imported offline (`.lrcat`, `.xmp`, `.photoslibrary`) or photos arrive across multiple ingest paths (originals, backup copies, Smart Previews, re-encoded JPEGs), Mudroom reconciles identity through three deterministic layers:

1. **Artifact & Location Roles (`LocationRole`):** Each `LocationBinding` carries `Original`, `BackupCopy`, `SmartPreview`, or `PreviewCache`. Preview/proxy roles never masquerade as full original bytes (`Asset::has_present_original()`, `Asset::is_offline()`).
2. **Capture & Perceptual Fingerprints (`CaptureFingerprint`):** Pure-Rust, `wasm32`-clean `dHash` (`9x8`) and DCT `pHash` (`32x32` -> `8x8` AC median) 64-bit hashes are paired with `original_filename`, `capture_time_utc`, `camera_make`, `camera_model`, `camera_serial`, `xmpMM:DocumentID` / `OriginalDocumentID`, and foreign `external_id`.
3. **3-Tier Matching & Safe Promotion (`mudroom-catalog::matching`):**
   - **Tier 1 (Exact `blake3`):** Attaches duplicate/moved replicas (`BackupCopy` / `Original`) onto the existing canonical `AssetId`.
   - **Tier 2 (Unambiguous Auto-Match):** Matches unique `xmpMM:DocumentID`/`external_id`, strong perceptual agreement (`dHash`/`pHash` Hamming `<= 8` without timestamp/camera conflict), or unique `(filename/stem + capture_time_utc ± 2s)` against an offline surrogate (`is_surrogate = true`). Offline surrogates promote atomically via `CatalogOp::PromoteAsset`, recording a commutative `AssetAlias` tombstone so CRDT sync converges without resurrecting retired surrogate IDs or losing ratings, tags, collections, or variants.
   - **Tier 3 (Ambiguous / Burst Ties):** Ties (`< 0.15` confidence margin) or fuzzy candidates never auto-merge; they emit `LinkSuggestion` (`pending` / `confirmed` / `rejected`) for explicit CLI confirmation (`mud lib import --list-links|--confirm-link|--reject-link`, `mud lib import`, `mud lib import --relink`, `mud lib import --promote`).

