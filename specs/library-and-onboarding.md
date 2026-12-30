---
title: Mudroom Library State, Terminology, Onboarding, & Lifecycle Operations
status: review
summary: Library vs. Catalog terminology, zero-config local SQLite Library onboarding, and first-class mirror, migrate, merge, and split lifecycle operations.
updated: 2026-12-30
---

# Mudroom Library State, Terminology, Onboarding, & Lifecycle Operations

- **Status:** `review` — Canonical terminology (`Library` vs. `Catalog`), zero-config local SQLite onboarding, and first-class `mirror` / `migrate` / `merge` / `split` lifecycle specification ready for owner review.
- **Companion specs:** [`architecture.md`](architecture.md) (§1.1 workflow-agnostic engines vs. bundled views, §3 CRDT truth + SQLite cache + `.xmp` interchange), [`io-view.md`](io-view.md) (`Locations`, offline path/file index, Git-model multi-repo CRDT sync, `ReadThroughMediaCache`, `Watchers`), [`catalog-view.md`](catalog-view.md) (`Catalog` View, Tag Hierarchy Explorer CRUD/DnD, Smart/Static Collections), [`edit.md`](edit.md) (`EditDelta`, `Variant`s, batch undo), [`search-and-tags.md`](search-and-tags.md) (typed `TagKey`/`TagValue`, `ProvenanceKind`, `SmartPredicate`), [`adapters.md`](adapters.md) (bidirectional 6-ecosystem import/conversion), [`ui-platforms.md`](ui-platforms.md) (`UiMode::Settings`, `PlatformFileBridge`, OS Keychain isolation).
- **Grounded codebase surfaces:**
  - `crates/mudroom-catalog/src/store.rs` (`CatalogCheckout`, `CatalogCheckoutManifest`, `CheckoutMode`, `SqliteCatalogStore`, `CATALOG_MANIFEST_NAME`, `CATALOG_SNAPSHOT_NAME`, `CATALOG_EVENTS_DIR`, `CATALOG_CACHE_DB_NAME`)
  - `crates/mudroom-catalog/src/postgres_store.rs` (`PostgresCatalogStore`, `PostgresHubConfig`, `TransportCatalogStore`, `sync`, `sync_with_events`, `CatalogSyncReport`, `CatalogSyncDetail`)
  - `crates/mudroom-catalog/src/crdt.rs` (`CatalogState`, `CanonicalCatalogSnapshot`, `CatalogEvent`, `CatalogOp`, `HlcTimestamp`, `HlcClock`, `encode_events_ndjson`, `decode_events_ndjson`, `read_actor_shards`, `write_actor_shard`)
  - `crates/mudroom-catalog/src/model.rs` (`Asset`, `LocationBinding`, `LocationKey`, `TagPath`, `TagKey`, `TagValue`, `Collection`, `CollectionKind`, `Variant`, `EditDelta`, `ActorId`)
  - `crates/mudroom-cli/src/catalog.rs` (`mud catalog {init, inspect, convert, merge, verify, search, tag, checkout, sync}`), `crates/mudroom-cli/src/config.rs` (`ConfigSource`, XDG discovery), `crates/mudroom-cli/src/upgrade.rs` (`XDG_DATA_HOME` resolution)

---

## 1. Purpose & Clean Terminology: `Library` vs. `Catalog`

A core design invariant across Mudroom is separating **storage topology (`I/O`)**, **taxonomy & grouping (`Catalog`)**, and **rendering (`Edit`)** while persisting all three together in one local-first **`Library`**.

### 1.1 Canonical Definitions (and Contrast with Lightroom)

| Term | Canonical Meaning in Mudroom | What It Owns |
| :--- | :--- | :--- |
| **`Library`** | **The complete unified persistent state** of a Mudroom workspace (local SQLite DB + optional `.mudroom/` CRDT checkout + remotes). | All three engine state layers:<br>1. **`I/O` state:** Registered `Location`s, offline path/file index (`location_index`), `LocationBinding`s across machines/NAS/cloud, `WatcherSpec` rules, `SeenStore` ingest journals, `WalUploadQueue` spool, `RepoRemote`s, and `ReadThroughMediaCache` metadata.<br>2. **`Catalog` state:** Hierarchical tags and collections that are many-to-many with photos (plus asset metadata/cull assertions and face regions).<br>3. **`Edit` state:** Non-destructive `Variant`s (master + virtual copies), parametric `EditDelta` recipes, `LookProfile` / `StyleProfile` references, crop/geometry specs, batch-undo logs, and lossless `.xmp` passthroughs. |
| **`Catalog`** | **Specifically the hierarchical tags and collections (and typed tag assertions) that are many-to-many with photos.** | `TagPath` hierarchies (`Place\|Japan\|Kyoto`), typed `TagKey`/`TagValue` assertions + `Human`/`Auto`/`Rejected` provenance, `Collection`s (`Static` albums, `Smart` predicates, `Container` sets), `FaceRegion`s, and asset descriptors (`title`, `description`, `cull\|*`). Does **not** own view definitions, staging lanes, watchers, or media transport queues. |

**Why Mudroom separates what Lightroom conflates:**
Adobe Lightroom Classic mashes **"Library"** and **"Catalog"** into one concept — its `.lrcat` database is called a "Catalog" while its UI calls the combined folder-tree + preview-cache + keyword + collection + import/export workspace the "Library module." Capture One similarly couples files, folders, and adjustments around a single Catalog-vs-Session split.

Mudroom cleanly untangles those axes:
- **`I/O`** owns *where bytes live, move, watch, and cache*.
- **`Catalog`** owns *how photos are tagged and grouped* (strictly many-to-many hierarchical tags, typed KV assertions, and collections).
- **`Edit`** owns *how photos are rendered non-destructively* (variants, recipes, geometry).
- **`Library`** is the *unified persistent state* holding all three (`I/O` + `Catalog` + `Edit`) so users back up, sync, migrate, merge, or split **one** coherent workspace without hunting across separate databases.
- **Views (`mudroom-ui`)** coordinate workflows across `I/O`, `Catalog`, and `Edit` (deciding which KV tags a view reads/writes and when to escalate from `< 1 ms` previews to `FullOriginal` RAWs).

### 1.2 Codebase & CLI Identifier Continuity

Existing Rust crate, struct, and CLI names in `crates/mudroom-catalog` (`CatalogState`, `SqliteCatalogStore`, `PostgresCatalogStore`, `TransportCatalogStore`, `CatalogCheckout`, `mud catalog`) already persist `LocationBinding`s and `Variant`s alongside tags and collections. **Existing Rust crate and CLI symbol names remain intact for backward compatibility**; documentation, UI labels, and lifecycle commands follow the crisp mapping below:

| Layer / Surface | Existing Implemented Identifier | Canonical Terminology & Forward Surface |
| :--- | :--- | :--- |
| Rust workspace crates | `mudroom-io`, `mudroom-catalog`, `mudroom-ui` | Unchanged crate names (`mudroom-catalog` houses the CRDT/store/adapter engine used by the `Library` state). |
| Default persistent store | `cache.sqlite` + `.mudroom/catalog/` (`CatalogCheckout`) | Single-file local **`Library`** DB (`$XDG_DATA_HOME/mudroom/library.sqlite`) holding `I/O` + `Catalog` + `Edit` state, backed by the same CRDT event log & snapshot format. |
| UI workspace navigation | `I/O`, `Catalog`, `Search`, `People`, `Edit`, `Settings` | `Library` lifecycle (`Welcome`, `Switch/Create Library`, `Mirror/Migrate/Merge/Split`) surfaces in **`Settings -> Library`** and **`I/O -> Repos & Sync`**; **`Catalog`** stays focused on browsing, hierarchical tags, and collections. |
| CLI commands | `mud catalog ...`, `mud io ...` | Preserve `mud catalog ...` and `mud io ...`; add `[planned]` `mud library {init, status, open, mirror, migrate, merge, split, doctor}` as the top-level Library lifecycle surface (delegating to shared `mudroom-catalog` / `mudroom-io` primitives). |

---

## 2. Zero-Friction Day-1 Onboarding & Default Local SQLite `Library`

### 2.1 Zero-Config Out-of-the-Box Local SQLite `Library`

First launch of `mud ui` or `mud` MUST work immediately with **zero Postgres server, zero background daemon, zero cloud sign-in, and zero required `.mudroom.toml` config**:

- **Default `Library` Path (Precedence & XDG Resolution):**
  1. Explicit `--library <PATH>` CLI flag or `MUDROOM_LIBRARY` environment variable (highest priority).
  2. Workspace-local `./.mudroom/library.sqlite` (when invoked inside an initialized project folder containing `.mudroom/`).
  3. `[library].library_path` in discovered `.mudroom.toml` (`crates/mudroom-cli/src/config.rs`).
  4. Standard user data directory (honoring `$XDG_DATA_HOME/mudroom/library.sqlite` first on all platforms, matching `crates/mudroom-cli/src/upgrade.rs` `resolve_mudroom_data_dir`, with platform fallbacks `$HOME/.local/share/mudroom/library.sqlite` on Unix/macOS and `%USERPROFILE%\.local\share\mudroom\library.sqlite` or `%LOCALAPPDATA%\mudroom\library.sqlite` in native desktop/GUI shells).
- **Single-File Unified SQLite Schema (`WAL + FTS5`):**
  Configured with `PRAGMA journal_mode = WAL; PRAGMA synchronous = NORMAL; PRAGMA foreign_keys = ON;`. One self-contained SQLite file persists:
  - **Library Identity & CRDT Truth:** `library_meta` (`library_id`, `schema_version`, `actor_id`, `split_parent_library_id`), `catalog_events` (`(actor_id, wall_ms, logical, op_kind, event_json)`), and `actor_watermarks`.
  - **`I/O` State:** `location_registry` (named `Location` registry + redacted URIs + `auth_env`), `location_index` (offline directory/file tree), `locations` (per-asset `LocationBinding`s), `watchers` (`WatcherSpec` rules), `seen_store` (dedup ingest journal), `wal_upload_queue` (pending offline uploads), `repo_remotes` (optional Git-model sync remotes), and `read_through_cache_meta` (LRU tiers/pins).
  - **`Catalog` State:** `assets`, `tags`, `typed_tags`, `collections`, `collection_items`, `face_regions`, and `catalog_fts` (`FTS5`, `unicode61`).
  - **`Edit` State:** `variants` (master + virtual copies, `EditDelta`, `LookProfile` / `StyleProfile` refs, crop/geometry, foreign XMP passthrough) and `edit_batches` (atomic batch-undo records).
- **Zero Lock-In & Cold Rebuildability:**
  Because `library.sqlite` stores the canonical CRDT `catalog_events` log alongside materialized query tables, users can export or rebuild `.mudroom/catalog/` (`snapshot.mudroom.cat.json` + `events/*.ndjson`), write `.xmp` sidecars, or promote to Postgres at any point without losing history or regenerating `blake3` `AssetId`s.

### 2.2 Three First-Run Onboarding Paths (UI Welcome & CLI)

When Mudroom opens a newly initialized, empty `library.sqlite`, it renders a clean **Onboarding Welcome Card** (accessible later via **`Settings -> Library`** or `mud library init`) offering three 1-click paths:

| Path | User Intent | Flow & Safety Guarantees |
| :--- | :--- | :--- |
| **1. Start Fresh (Local Folders & Watchers)** | Organize existing folders on disk or start ingesting straight from SD/CFexpress cards. | 1. Click **`Add Photo Folder / Drive`** (`PlatformFileBridge`) or **`Create Card / Hot-Folder Watcher`**.<br>2. Choose **Index in Place** (non-destructive: registers `Location`, scans `location_index`, computes `blake3`, extracts `< 1 ms` embedded previews, imports existing `.xmp` sidecars without copying/moving files) **or** **Ingest (`M -> N`)** (copies/moves into organized date/camera templates via `I/O -> Ingest`).<br>3. Opens directly into `Catalog` / `I/O` with zero external setup. |
| **2. Connect / Clone a Remote Library Repo** | Join an existing studio `Postgres` hub or personal NAS/S3/GCS Library mirror from a new machine. | 1. Enter `postgres://...`, `smb://...`, `s3://...`, `gs://...`, or `sftp://...` repo URI (credentials via env var or OS Keychain — never written to SQLite or `.mudroom.toml`).<br>2. Mudroom assigns a fresh device `ActorId`, runs an initial `fetch` of CRDT snapshot + `events/*.ndjson`, registers the remote as `origin`, and populates `library.sqlite`.<br>3. All `Locations`, offline path trees, `Catalog` tags/collections, and `Edit` variants appear immediately; media fetches lazily through `ReadThroughMediaCache`. |
| **3. Import an Existing Library / Catalog** | Migrate from Lightroom Classic (`.lrcat`), Capture One (`.cocatalogdb` / `.cosessiondb`), Apple Photos (`.photoslibrary` / PhotoKit / manifest), darktable (`library.db`), digiKam (`digikam4.db`), Photo Mechanic, or `.xmp` trees (`adapters.md`). | 1. Pick the source catalog file/bundle (`--ignore-locks` read-only snapshot if source app is open).<br>2. View a **Dry-Run Preflight Report** (asset count, discovered `Location`s, hierarchical tags, collections, ratings/flags, and `FidelityTier::{Lossless, Approximate, Passthrough}` summary).<br>3. Import emits deterministic HLC CRDT events into `library.sqlite` **without modifying the source app's database or moving raw files**. |

### 2.3 Multiple Named Libraries vs. One Unified Library

Most photographers need **one** unified `library.sqlite` (using hierarchical `Catalog` tags, `Collection`s, and `Location`s instead of splitting shoots into fragile per-job catalogs). Power users who require strict isolation (e.g., studio vs. personal, or client handoffs) can initialize additional Libraries (`mud library init <PATH>`) or extract/rejoin portable slices via `split` and `merge` (§3.3–3.4).

---

## 3. First-Class Library Lifecycle Operations (`mirror`, `migrate`, `merge`, `split`)

All four lifecycle operations share two safety invariants:
1. **Preflight `--dry-run` Parity:** Every destructive or multi-record lifecycle command (`migrate`, `merge`, `split`) supports `--dry-run` (and UI preview confirmation) emitting deterministic asset, location, tag, collection, and variant counts before mutating target state.
2. **Non-Destructive Source Preservation:** Originals on disk and source Libraries are never deleted or overwritten in place unless explicitly requested after target verification (e.g., `--prune-source` on `split --mode archive-extract`).

### 3.1 `mirror` — Git-Model Multi-Repo / Multi-Machine Sync

`mirror` synchronizes a local `Library` (`library.sqlite` or `.mudroom/catalog/`) with `1+` named `RepoRemote`s (`PostgresCatalogStore` hubs and `TransportCatalogStore` cloud/NAS/USB-shuttle bundles) using the Git-model CRDT protocol defined in [`io-view.md`](io-view.md) §4:

- **What Syncs Everywhere (Shared CRDT State):**
  - **`I/O`:** Canonical `LocationBinding`s (`(AssetId, EndpointUri, RelPath, present, sidecar_blake3)`), so every machine sees where originals live across all drives/NAS/cloud buckets even when offline.
  - **`Catalog`:** Assets, ratings/flags/colors, hierarchical `TagPath`s, typed tags + `Human`/`Auto`/`Rejected` provenance, `Collection`s (`Static`, `Smart`, `Container`), and `FaceRegion`s.
  - **`Edit`:** `Variant`s, `EditDelta` recipes, `LookProfile` / `StyleProfile` refs, crop/geometry specs, and `.xmp` passthroughs.
- **What Stays Machine-Local (Never Pollutes Mirrors):**
  - Transient un-ingested scratch directory scans (`location_index` entries lacking `AssetId`), local `ReadThroughMediaCache` pixel/proxy files, local `WalUploadQueue` spool state, local UI preferences (`Settings`), and machine-specific `WatcherSpec` mount bindings (unless explicitly exported as a shared template).
- **Execution & Convergence (`sync_with_events`):**
  1. **`fetch`:** Pull remote `CatalogEvent`s newer than local `actor_watermarks`.
  2. **Commutative CRDT `merge`:** Apply via `HlcTimestamp(wall_ms, logical, actor_id)` LWW registers and per-item collection tombstones — strictly associative, commutative, and idempotent regardless of sync topology (`Laptop <-> NAS Mirror <-> Postgres Origin <-> Workstation`).
  3. **`push` (unless `ReadOnlyMirror`):** Atomically append local events newer than `remote_watermarks[remote.name]`, advancing watermarks **only after confirmed remote commit**.
  4. **Optional Media Cache Sync (`--with-media`):** Optionally pair metadata `mirror` with `ReadThroughMediaCache` smart-proxy prefetch or `WalUploadQueue` drain to central media `Location`s.

### 3.2 `migrate` — Backend, Host, Path-Prefix, & Schema Migration

`migrate` handles structural moves across storage backends, hosts, mount points, and schema revisions:

| Migration Kind | Direction / Scope | Mechanics & Safety Invariants |
| :--- | :--- | :--- |
| **Backend Promotion / Offboarding** | `SQLite <-> Postgres` (`library.sqlite` <-> `PostgresCatalogStore`), or `SQLite <-> .mudroom/catalog/` checkout | Replays the complete canonical `CatalogEvent` log + `CanonicalCatalogSnapshot` + `actor_watermarks` into the target backend (`Postgres` DDL or standalone `library.sqlite`), verifying asset/collection/variant count parity and optionally binding the Postgres DB as `origin` in `repo_remotes`. Enables zero-config day-1 SQLite users to promote cleanly to a shared studio Postgres hub (or pull a Postgres hub back to standalone SQLite) with zero `AssetId` drift. |
| **Host / Mount / Path-Prefix Rebinding** | `Location` `EndpointUri` & `RelPath` rewrites (e.g., `file:///Volumes/Archive` -> `file:///mnt/nas/archive`, or NAS -> `s3://archive`) | Rewrites `location_registry` / `location_index`, and emits `CatalogOp::UpsertLocation` / `RemoveLocation` CRDT events atomically without re-transferring bytes (`RemoveLocation` is for retiring/moving a mount globally; two machines concurrently mounting the same share at different local paths keep both bindings or use a local alias). Verifies sample/full `(byte_len, blake3)` matches on reachable targets before committing when `--verify` is enabled. |
| **Host Hardware Move** | Machine A -> Machine B | Exports a portable bundle (`library.sqlite` + optional `locations` map, or syncs via `mirror`), assigns a fresh `ActorId` on Machine B (never reusing Machine A's `ActorId` so HLC clocks stay collision-free), and rebinds local drive paths. |
| **Schema Upgrade** | `library_meta.schema_version` `N -> N+1` | Runs inside an atomic transaction after writing a timestamped pre-migration backup (`library.sqlite.bak.<ts>`). If any step fails, rolls back cleanly and supports cold rebuild from canonical `catalog_events`. |

### 3.3 `merge` — Conflict-Free Combination of Independent Libraries

`merge` combines two or more independent `Library` stores (`A` + `B`, e.g., two separate shoots, a freshly imported `.lrcat` + existing `library.sqlite`, or two long-diverged laptops) into one unified `Library`:

- **Content-Addressed Deduplication (`blake3`) + Surrogate Reconciliation:**
  - Assets with matching `blake3` `AssetId` (`AssetKey`) unify cleanly: their `I/O` `LocationBinding` sets union automatically so every physical replica across both Libraries remains tracked.
  - Unhashed external surrogates (`surrogate:` / offline `.lrcat` entries) matching a hashed asset on `(capture_time, stem, camera_serial)` or high-confidence perceptual hash follow the explicit `LinkSuggestion` triage policy (deterministic auto-link when unambiguous; queued in `Catalog -> Links` `CompareView` when ambiguous).
- **Per-Layer Conflict Resolution:**
  - **`I/O`:** Union of `Location`s, `LocationBinding`s, and `WatcherSpec`s (if two distinct `Location` URIs share a display name, disambiguate cleanly as `"Name (2)"`).
  - **`Catalog`:** HLC LWW per scalar metadata register (`rating`, `flag`, `color_label`, `title`, `description`); set/CRDT union of `TagPath`s and typed tags (`Human` and `Rejected` always beat `Auto`); `Collection`s merge by `CollectionId` (`Static` item lists merge via per-item LWW registers; distinct `CollectionId`s with identical parent + name are either merged with `--merge-collections-by-name` or disambiguated safely).
  - **`Edit`:** Controlled by `EditConflictPolicy`:
    - **`PreserveAsVirtualCopy` (default for `merge`):** When both Libraries have non-identical concurrent edits on the **same `VariantId`** (e.g., both edited the `master` variant differently), HLC LWW determines the `master` variant while the displaced edit is **preserved automatically as a named virtual copy** (`Variant { id: deterministic_variant_id(variant_id, displaced_hlc), is_master: false, name: Some("Merged (<source_actor>)") }`) — guaranteeing deterministic idempotency on re-merge and zero silently overwritten creative work.
    - **`HlcLww`:** Standard strict LWW convergence when running automated multi-machine `mirror` sync.

### 3.4 `split` — Portable Sub-Library Extraction & Clean Re-Merge Roundtrip

`split` extracts a self-contained sub-`Library` from a parent `Library` scoped by any `SmartPredicate` / `search_dsl` query (e.g., `col:"Japan 2026"`, `tag:Client|Acme|*`, `loc:TravelSSD`, `rating:>=3 captured:2026-06-01..2026-06-15`):

- **What the Extracted Sub-`Library` Carries:**
  1. **Scoped `I/O` State:** All `Location` definitions and `LocationBinding`s referenced by the matched assets, plus optional `--export-media <tier>` (`SmartProxy2048` or `FullOriginal`) written into a portable `ReadThroughMediaCache` or target drive `Location` for offline travel.
  2. **Scoped `Catalog` State:** Matched `Asset`s, their hierarchical `TagPath`s and typed tags/provenance, `FaceRegion`s, and relevant `Collection`s (including ancestor `CollectionRole::Set` / `Project` containers needed to keep hierarchy intact, with `Static` collections pruned to only matched items).
  3. **Scoped `Edit` State:** All `Variant`s (`master` + virtual copies), `EditDelta`s, `LookProfile` refs, and batch metadata for the matched assets.
- **Two Explicit Split Modes:**
  1. **`CheckoutSlice` (Travel / Field Branch — Default, Designed to `merge` Back Later):**
     - Records `split_parent_library_id` and assigns a **fresh device `ActorId`** (`laptop-field`) for new field edits/culls.
     - **Zero-Clobber Roundtrip Guarantee (Critical Invariant):**
       - `split` emits **zero `CatalogOp::DeleteAsset`, `RemoveCollection`, or `RemoveCollectionItem` tombstones** for the parent assets or unmatched collection items left behind.
       - All carried-over registers preserve their **original `ActorId` and `HlcTimestamp`s** (embedded in the scoped base snapshot without advancing a third peer's `actor_watermarks` past omitted out-of-scope parent events — a `CheckoutSlice` MUST only merge back into its parent or push its fresh-`ActorId` events, never acting as a full `mirror` source for parent history).
       - Any edits, ratings, culls, tags, or virtual copies created on the travel laptop emit events **strictly under the fresh `ActorId`** and **strictly for the scoped assets (or newly ingested field photos)**.
       - When the photographer returns and runs **`mud library merge`** (or **`mirror`** pushing only the fresh-`ActorId` events) back into the parent `Library` weeks later, **only** the new/changed field events apply — **never** deleting, tombstoning, or clobbering unrelated parent photos, tags, or collections.
  2. **`ArchiveExtract` (Independent Fork / Client Handoff):**
     - Generates an independent `library_id` (`split_parent_library_id = None` lineage detached) suitable for delivering a standalone client archive or splitting a multi-year monolith into separate yearly Libraries.
     - Optional `--prune-source` (requires explicit confirmation + `--dry-run` review first) emits `CatalogOp::DeleteAsset` tombstones or removes extracted entries from the parent `Library` **only after** the target sub-`Library` passes integrity verification (`mud catalog verify` / `blake3` check).

---

## 4. Configuration, UI Entry Points, CLI & HTTP/PWA Parity

### 4.1 Discovery & Configuration (`XDG` + `.mudroom.toml`)

- Default `Library` path resolves via `--library <PATH>` -> `MUDROOM_LIBRARY` -> `./.mudroom/library.sqlite` -> `[library].library_path` -> `$XDG_DATA_HOME/mudroom/library.sqlite` (zero config required).
- Optional `[library]` section in `.mudroom.toml` (`crates/mudroom-core/src/schema.rs`) specifies default `library_path`, `actor_id`, `read_through_cache_max_bytes`, and credential-free `repo_remotes` (`auth_env` / OS Keychain bindings only — never plaintext passwords).

### 4.2 UI Entry Points (`mudroom-ui`)

- **First-Run Onboarding Welcome (`UiMode::Catalog` / `UiMode::Io` empty state):** Presents the 3 onboarding paths (§2.2) with native file/folder pickers (`PlatformFileBridge`) and read-only dry-run previews.
- **`Settings -> Library` (`UiMode::Settings`):** Displays active `Library` path/ID/actor, storage breakdown (`I/O` locations/cache vs. `Catalog` assets/tags vs. `Edit` variants), and guided modals for **`Migrate Backend / Rebind Paths`**, **`Merge Another Library`**, and **`Split Sub-Library`** (all running `--dry-run` preview first).
- **`I/O -> Repos & Sync` (`UiMode::Io`):** Manages `mirror` remotes (`origin` + mirrors), ahead/behind lag, and auto-sync toggles (`io-view.md` §4).

### 4.3 CLI & HTTP/PWA Parity

| Lifecycle Operation | CLI (`[planned]` `mud library` + existing `mud catalog` / `mud io`) | HTTP/SSE PWA Backend (`mud ui --web`) |
| :--- | :--- | :--- |
| **Init / Open / Status / Doctor** | `[planned]` `mud library {init, open, status, doctor}` (`--json`; backed by existing `mud catalog {init, verify}`, `mud doctor`) | `[planned]` `GET /api/library/status`, `POST /api/library/{init,open}` |
| **Onboard Import** | `mud catalog inspect <src>`, `mud catalog convert <src> <dst> --dry-run` | `POST /api/catalog/open`, `POST /api/catalog/convert` (dry-run preview before commit) |
| **`mirror`** | `[planned]` `mud library mirror [--repo <name> \| --all]` & `mud catalog repo` (backed by existing `mud catalog {checkout, sync}`) | `[planned]` `GET/POST /api/catalog/repos`; `POST /api/catalog/sync` + SSE `/api/events` |
| **`migrate`** | `[planned]` `mud library migrate --to <sqlite\|postgres\|checkout> [--rebind-prefix <from>=<to>] --dry-run` | `[planned]` `POST /api/library/migrate/{plan,apply}` (blocked if offline in PWA mode) |
| **`merge`** | `[planned]` `mud library merge <other...> --out <target> [--edit-conflict preserve-virtual-copy\|hlc-lww] --dry-run` (upgrading existing `mud catalog merge`) | `[planned]` `POST /api/library/merge/{plan,apply}` |
| **`split`** | `[planned]` `mud library split --query "<DSL>" --out <target> --mode <checkout-slice\|archive-extract> [--export-media <tier>] --dry-run` | `[planned]` `POST /api/library/split/{plan,apply}` |

All HTTP endpoints enforce bearer/cookie auth (`HttpOnly; SameSite=Strict; Path=/api`), `Redactor` secret scrubbing (`redact_uri_credentials`), `RelPath` path jailing, and fail-closed offline guards for destructive/migration operations in PWA mode (`specs/ui-platforms.md` §3.4–3.5).

---

## 5. Phased Rollout & Non-Goals

### Rollout Phases

- **`[P0]` Default Local SQLite `Library` & Onboarding Welcome:**
  - Resolve `$XDG_DATA_HOME/mudroom/library.sqlite` out of the box with zero Postgres/config prerequisites (`LibraryConfig` / `LibraryStore` facade unifying `I/O` tables + `SqliteCatalogStore` + `Edit` variants/batches in one SQLite `WAL + FTS5` file).
  - Add the 3-path First-Run Welcome Card (`Start Fresh`, `Clone/Connect Remote Repo`, `Import Existing Catalog`) in `mudroom-ui` and `mud library {init, status}`.
- **`[P1]` `mirror`, `migrate`, `merge` (with Virtual-Copy Conflict Preservation), & `split` (`CheckoutSlice` Roundtrip):**
  - Implement `mud library mirror` (wrapping multi-remote `sync_with_events`), `mud library migrate` (`SQLite <-> Postgres`, checkout export/pack, prefix rebind + `--dry-run`), `mud library merge` (`EditConflictPolicy::PreserveAsVirtualCopy` + `LinkSuggestion` handoff), and `mud library split` (`CheckoutSlice` zero-clobber roundtrip + `ArchiveExtract`).
  - Surface **`Settings -> Library`** lifecycle dialogs with mandatory dry-run preview tables.
- **`[P2]` Portable Media Slice Export, Schema Auto-Migrator, & E2E Roundtrip Gates:**
  - Wire `--export-media <tier>` for travel `split` bundles (`ReadThroughMediaCache` seeding), automated backup-guarded schema migrations, and property/integration tests proving `split -> independent offline edits/culls -> merge` preserves 100% of parent and field changes without tombstoning unrelated assets.

### Non-Goals

- **No breaking renames of existing Rust crates or CLI subcommands:** `mudroom-catalog` and `mud catalog` remain supported; terminology clarifies `Library` vs. `Catalog` without churning existing APIs.
- **No silent overwrites or implicit destructive pruning:** `merge` preserves conflicting concurrent edits via virtual copies by default, and `split` never deletes source assets unless `--mode archive-extract --prune-source` is explicitly confirmed after `--dry-run` and target verification.
- **No Rust code modifications in this specification:** Implementation lands in follow-on `[P0]`–`[P2]` tasks.
