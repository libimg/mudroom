---
title: Mudroom Store State, Terminology, Onboarding, & Lifecycle Operations
status: review
summary: Store vs. Catalog terminology, zero-config local SQLite Store onboarding, append-only .ndjson.gz op-file sync, and mirror, migrate, merge, and split lifecycle operations.
updated: 2026-12-31
---

# Mudroom Store State, Terminology, Onboarding, & Lifecycle Operations

- **Status:** `review` — Canonical terminology (`Store` / `Library` vs. `Catalog`), zero-config local SQLite Store (`library.sqlite` + `local.sqlite`) onboarding, append-only `.ndjson.gz` op-file + 256-shard `ckpt/` sync (`mud lib sync`), synced `LocationDef`/`ReplicaState` multi-path ledger, causal atomic `EditRecipe`/`VariantRecipeMvr`, schema-opaque `WorkspaceDoc` views, and `mirror` / `migrate` / `merge` / `split` lifecycle specification.
- **Companion specs:** [`architecture.md`](architecture.md) (§1.1 workflow-agnostic engines vs. bundled views, §3 CRDT truth + SQLite Store index + `.xmp` interchange), [`io-view.md`](io-view.md) (`Locations`, offline path/file index, distributed CRDT op-file sync, `ReadThroughMediaCache`, `Watchers`), [`catalog-view.md`](catalog-view.md) (`Catalog` View, Tag Hierarchy Explorer CRUD/DnD, Smart/Static Collections), [`edit.md`](edit.md) (`EditDelta`, `Variant`s, batch undo), [`search-and-tags.md`](search-and-tags.md) (typed `TagKey`/`TagValue`, `ProvenanceKind`, `SmartPredicate`), [`adapters.md`](adapters.md) (bidirectional 6-ecosystem import/conversion), [`ui-platforms.md`](ui-platforms.md) (`UiMode::Settings`, `PlatformFileBridge`, OS Keychain isolation).
- **Grounded codebase surfaces:**
  - `crates/mudroom-catalog/src/store.rs` (`SqliteCatalogStore`, `TransportCatalogStore`, `CatalogCheckout`, `CatalogCheckoutManifest`, `CheckoutMode`, `sync`, `sync_with_events`, `CatalogSyncReport`, `CatalogSyncDetail`, `CATALOG_MANIFEST_NAME`, `CATALOG_SNAPSHOT_NAME`, `CATALOG_EVENTS_DIR`, `CATALOG_CACHE_DB_NAME`)
  - `crates/mudroom-catalog/src/library.rs` (`LibraryStore`, `LibraryStatus`, `MigrateTarget`, `MirrorDirection`, `SplitMode`, `open_remote_hub`)
  - `crates/mudroom-catalog/src/crdt.rs` (`CatalogState`, `CanonicalCatalogSnapshot`, `CatalogEvent`, `CatalogOp`, `HlcTimestamp`, `HlcClock`, `encode_events_ndjson`, `decode_events_ndjson`, `read_actor_shards`, `write_actor_shard`)
  - `crates/mudroom-catalog/src/model.rs` (`Asset`, `LocationBinding`, `LocationKey`, `TagPath`, `TagKey`, `TagValue`, `Collection`, `CollectionKind`, `Variant`, `EditDelta`, `ActorId`)
  - `crates/mudroom-cli/src/library.rs` (`mud lib {init, status, remote, sync, import, export, convert, query}`), `crates/mudroom-cli/src/config.rs` (`ConfigSource`, XDG discovery), `crates/mudroom-cli/src/upgrade.rs` (`XDG_DATA_HOME` resolution)

---

## 1. Purpose & Clean Terminology: `Store` vs. `Catalog`

A core design invariant across Mudroom is separating **storage topology (`I/O`)**, **taxonomy & grouping (`Catalog`)**, and **rendering (`Edit`)** while persisting all three together in one local-first **`Library` / `Store`** (`mud lib`).

### 1.1 Canonical Definitions (and Contrast with Lightroom)

| Term | Canonical Meaning in Mudroom | What It Owns |
| :--- | :--- | :--- |
| **`Store`** | **The complete unified persistent state** of a Mudroom workspace (`library.sqlite` rebuildable `O(Δ)` CRDT query index + `local.sqlite` machine-local I/O/cache state + immutable `.ndjson.gz` op-files & 256-shard `ckpt/` remotes). | All four layers:<br>1. **`I/O` state:** Synced `LocationDef`/`ReplicaState` multi-path ledger (`(asset_id, location_id, rel_path)`), plus machine-local `local.sqlite` mount aliases, offline path/file index (`location_index`), `WatcherSpec` rules, `SeenStore` ingest journals, `WalUploadQueue` spool, `RepoRemote`s, and `ReadThroughMediaCache` metadata.<br>2. **`Catalog` state:** Hierarchical tags and collections that are many-to-many with photos (plus asset metadata/cull assertions and face regions).<br>3. **`Edit` state:** Non-destructive `Variant`s (master + virtual copies), causal atomic `EditRecipe`/`VariantRecipeMvr` (`base_revs`), `LookProfile` / `StyleProfile` references, crop/geometry specs, batch-undo logs, and lossless `.xmp` passthroughs.<br>4. **Synced Views:** Schema-opaque, namespaced LWW `WorkspaceDoc` views (saved views, searches, presets, tabs; ephemeral UI scroll/zoom/selection stays local). |
| **`Catalog`** | **Specifically the hierarchical tags and collections (and typed tag assertions) that are many-to-many with photos.** | `TagPath` hierarchies (`Place\|Japan\|Kyoto`), typed `TagKey`/`TagValue` assertions + `Human`/`Auto`/`Rejected` provenance, `Collection`s (`Static` albums, `Smart` predicates, `Container` sets), `FaceRegion`s, and asset descriptors (`title`, `description`, `cull\|*`). Does **not** own view definitions, staging lanes, watchers, or media transport queues. |

**Why Mudroom separates what Lightroom conflates:**
Adobe Lightroom Classic mashes **"Library"** and **"Catalog"** into one concept — its `.lrcat` database is called a "Catalog" while its UI calls the combined folder-tree + preview-cache + keyword + collection + import/export workspace the "Library module." Capture One similarly couples files, folders, and adjustments around a single Catalog-vs-Session split. Calling Mudroom's unified store **`Library` / `Store`** (`mud lib`) avoids "Library vs. Catalog" ambiguity:
- **`I/O`** owns *where bytes live, move, watch, and cache*.
- **`Catalog`** owns *how photos are tagged and grouped* (strictly many-to-many hierarchical tags, typed KV assertions, and collections).
- **`Edit`** owns *how photos are rendered non-destructively* (variants, causal atomic recipes, geometry).
- **`Store`** is the *unified persistent & synced state* holding all three (`I/O` + `Catalog` + `Edit` + `WorkspaceDoc` views) so users back up, sync, migrate, merge, or split **one** coherent workspace without hunting across separate databases.
- **Views (`mudroom-ui`)** coordinate workflows across `I/O`, `Catalog`, and `Edit` (deciding which KV tags a view reads/writes and when to escalate from `< 1 ms` previews to `FullOriginal` RAWs).

### 1.2 Codebase & CLI Identifier Continuity

Existing Rust crate and internal identifiers in `crates/mudroom-catalog` (`CatalogState`, `SqliteCatalogStore`, `TransportCatalogStore`, `LibraryStore`) persist `LocationBinding`s and `Variant`s alongside tags and collections. **Slices 1–5 remove `PostgresCatalogStore`, roll out `O(Δ)` SQLite + `local.sqlite` + `.ndjson.gz` op-files, synced `LocationDef`/`ReplicaState`, causal `EditRecipe`, `WorkspaceDoc`, Web UI `Store` / `CompareView` updates, and collapse the CLI to the final minimal `mud {io, lib, edit, ui}` grammar with strictly 8 subcommands on `mud lib` (`init`, `status`, `remote`, `sync`, `import`, `export`, `convert`, `query`):**

| Layer / Surface | Existing Implemented Identifier | Canonical Terminology & Forward Surface |
| :--- | :--- | :--- |
| Rust workspace crates | `mudroom-io`, `mudroom-catalog`, `mudroom-ui` | Unchanged crate names (`mudroom-catalog` houses the CRDT/store/adapter engine used by the `Store` / `Library` state). |
| Default persistent store | `library.sqlite` (`LibraryStore`) + `CatalogCheckout` | Split into **`library.sqlite`** (rebuildable `O(Δ)` materialized CRDT index + FTS5) + **`local.sqlite`** (machine-local watchers/mount aliases/upload-queue/cache) + immutable **`ops/<actor>/<seq:012>-<blake3_32>.ndjson.gz`** & 256-shard **`ckpt/`** remotes. |
| UI workspace navigation | `I/O`, `Catalog`, `Edit`, `People`, `Settings`, `Onboarding` | `Store` / `Library` lifecycle (`Welcome`, `Switch/Create`, `Remote/Sync/GC/Merge`) surfaces in **`Settings -> Store`** and **`I/O -> Store & Sync`**, with calm **`CompareView`** for `EditRecipe` multi-value register conflicts; **`Catalog`** stays focused on browsing, hierarchical tags, and collections. |
| CLI commands | `mud lib` (`library` alias), `mud io`, `mud edit`, `mud ui` | Minimal symmetric **`mud {io, lib, edit, ui}`** (+ `doctor`, `upgrade`), with `mud lib {init, status, remote, sync, import, export, convert, query}`. |

---

## 2. Zero-Friction Day-1 Onboarding & Default Local SQLite `Store`

### 2.1 Zero-Config Out-of-the-Box Local SQLite `Store`

First launch of `mud ui` or `mud` MUST work immediately with **zero database server, zero background daemon, zero cloud sign-in, and zero required `.mudroom.toml` config**:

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
  Because the Store commits touched-row `O(Δ)` UPSERTs alongside unflushed `catalog_events` in one atomic SQLite WAL transaction and flushes immutable `ops/<actor>/<seq:012>-<blake3_32>.ndjson.gz` + 256-shard `ckpt/` (`shard_00..ff.ndjson.gz` + `globals.ndjson.gz`), users can rebuild `library.sqlite` cold from any remote/local op-file stream, write `.xmp` sidecars, or sync across any of the 11 `mudroom-io` backends at any point without losing history or regenerating `blake3` `AssetId`s.

### 2.2 Three First-Run Onboarding Paths (UI Welcome & CLI)

When Mudroom opens a newly initialized, empty Store (`library.sqlite`), it renders a clean **Onboarding Welcome Card** (accessible later via **`Settings -> Store`** or `mud lib init`) offering three 1-click paths:

| Path | User Intent | Flow & Safety Guarantees |
| :--- | :--- | :--- |
| **1. Start Fresh (Local Folders & Watchers)** | Organize existing folders on disk or start ingesting straight from SD/CFexpress cards. | 1. Click **`Add Photo Folder / Drive`** (`PlatformFileBridge`) or **`Create Card / Hot-Folder Watcher`**.<br>2. Choose **Index in Place** (non-destructive: registers `Location`, scans `location_index`, computes `blake3`, extracts `< 1 ms` embedded previews, imports existing `.xmp` sidecars without copying/moving files) **or** **Ingest (`M -> N`)** (copies/moves into organized date/camera templates via `I/O -> Ingest`).<br>3. Opens directly into `Catalog` / `I/O` with zero external setup. |
| **2. Connect / Clone a Remote Store** | Join an existing shared NAS/S3/GCS/HTTP Store remote from a new machine. | 1. Enter `file://...`, `smb://...`, `s3://...`, `gs://...`, `https://...`, or `sftp://...` remote URI (credentials via env var or OS Keychain — never written to SQLite or `.mudroom.toml`).<br>2. Mudroom assigns a fresh device `ActorId`, runs `clone` / initial `pull` of the newest `ckpt/` + unseen `ops/<actor>/<seq:012>-<blake3_32>.ndjson.gz`, registers the remote as `origin`, and populates `library.sqlite`.<br>3. All `LocationDef`/`ReplicaState` entries, `Catalog` tags/collections, `EditRecipe` variants, and `WorkspaceDoc` views appear immediately; media fetches lazily through `ReadThroughMediaCache`. |
| **3. Import an Existing Library / Catalog** | Migrate from Lightroom Classic (`.lrcat`), Capture One (`.cocatalogdb` / `.cosessiondb`), Apple Photos (`.photoslibrary` / PhotoKit / manifest), darktable (`library.db`), digiKam (`digikam4.db`), Photo Mechanic, or `.xmp` trees (`adapters.md`). | 1. Pick the source catalog file/bundle (`--ignore-locks` read-only snapshot if source app is open).<br>2. View a **Dry-Run Preflight Report** (asset count, discovered `Location`s, hierarchical tags, collections, ratings/flags, and `FidelityTier::{Lossless, Approximate, Passthrough}` summary).<br>3. Import emits deterministic HLC CRDT events into `library.sqlite` **without modifying the source app's database or moving raw files**. |

### 2.3 Multiple Named Libraries vs. One Unified Library

Most photographers need **one** unified `library.sqlite` (using hierarchical `Catalog` tags, `Collection`s, and `Location`s instead of splitting shoots into fragile per-job catalogs). Power users who require strict isolation (e.g., studio vs. personal, or client handoffs) can initialize additional Libraries (`mud lib init <PATH>`) or extract/rejoin portable slices via `mud lib sync --split-out` and `mud lib sync --from` (§3.3–3.4).

---

## 3. First-Class Library Lifecycle Operations (`mirror`, `migrate`, `merge`, `split`)

All four lifecycle operations share two safety invariants:
1. **Preflight `--dry-run` Parity:** Every destructive or multi-record lifecycle command (`--rebind-prefix`, `--from`, `--split-out`) supports `--dry-run` (and UI preview confirmation) emitting deterministic asset, location, tag, collection, and variant counts before mutating target state.
2. **Non-Destructive Source Preservation:** Originals on disk and source Libraries are never deleted or overwritten in place unless explicitly requested after target verification (e.g., `--prune-source` on `mud lib sync --split-out ... --split-mode archive-extract`).

### 3.1 `sync` — Multi-Remote / Multi-Machine Store Sync

Store sync (`mud lib sync [--push|--pull|--compact]`) synchronizes a local Store (`library.sqlite`) with `1+` named `RepoRemote`s (cloud/NAS/HTTP/USB-shuttle remotes on all 11 `mudroom-io` backends or local SQLite replicas) using the append-only op-file CRDT protocol defined in [`io-view.md`](io-view.md) §4:

- **What Syncs Everywhere (Shared CRDT State):**
  - **`I/O`:** Synced `LocationDef` (stable UUIDs + per-device mount aliases in `local.sqlite`) & `ReplicaState` multi-path ledger (`(asset_id, location_id, rel_path)`), so every machine sees where originals live across all drives/NAS/cloud buckets even when offline.
  - **`Catalog`:** Assets, ratings/flags/colors, hierarchical `TagPath`s, typed tags + `Human`/`Auto`/`Rejected` provenance, `Collection`s (`Static`, `Smart`, `Container`), and `FaceRegion`s.
  - **`Edit`:** `Variant`s, causal atomic `EditRecipe`/`VariantRecipeMvr` (`base_revs`), `LookProfile` / `StyleProfile` refs, crop/geometry specs, and `.xmp` passthroughs.
  - **`WorkspaceDoc` Views:** Schema-opaque, namespaced LWW saved views/searches/presets/tabs.
- **What Stays Machine-Local (`local.sqlite`, Never Pollutes Mirrors):**
  - Local mount aliases for `LocationDef`s, transient un-ingested scratch directory scans (`location_index` entries lacking `AssetId`), local `ReadThroughMediaCache` pixel/proxy files, local `WalUploadQueue` spool state, local UI preferences (scroll, zoom, selection, open drawer, theme), and machine-specific `WatcherSpec` bindings.
- **Execution & Convergence (`mud lib sync` / `sync_with_events`):**
  1. **`pull`:** Fetch newest `ckpt/` (if needed) + unseen `ops/<actor>/<seq:012>-<blake3_32>.ndjson.gz` from remote, verify `blake3`, and apply incrementally (`O(Δ)` UPSERTs) into `library.sqlite`.
  2. **Commutative CRDT `merge`:** Apply via `HlcTimestamp(wall_ms, logical, actor_id)` LWW registers, per-item collection tombstones, and causal `base_revs` `VariantRecipeMvr` — strictly associative, commutative, and idempotent regardless of sync topology (`Laptop <-> USB/NAS Mirror <-> S3 Origin <-> Workstation`).
  3. **`push` (unless `ReadOnlyMirror`):** Compress unflushed local events into `ops/<actor_id>/<seq:012>-<blake3_32>.ndjson.gz`, verify no duplicate-`(actor_id, seq)` hash mismatch on remote `list()`, upload atomically via `DestEndpoint::open_staged`, and advance local `seq` + prune checkpointed local `catalog_events`.
  4. **Optional Media Cache Sync (`--with-media`):** Optionally pair metadata sync with `ReadThroughMediaCache` smart-proxy prefetch or `WalUploadQueue` drain to central media `Location`s.

### 3.2 `migrate` — Backend, Host, Path-Prefix, & Schema Migration

`migrate` handles structural moves across SQLite files, checkout directories, hosts, mount points, and schema revisions:

| Migration Kind | Direction / Scope | Mechanics & Safety Invariants |
| :--- | :--- | :--- |
| **Store Export / Replica Copy** | `SQLite <-> SQLite` or `SQLite <-> .mudroom/catalog/` checkout | Replays the complete canonical `CatalogEvent` log + `CanonicalCatalogSnapshot` + `actor_watermarks` into the target SQLite Store or checkout directory, verifying asset/collection/variant count parity with zero `AssetId` drift. |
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
       - When the photographer returns and runs **`mud lib sync --from`** (or **`mud lib sync --push`** pushing only the fresh-`ActorId` events) back into the parent `Library` weeks later, **only** the new/changed field events apply — **never** deleting, tombstoning, or clobbering unrelated parent photos, tags, or collections.
  2. **`ArchiveExtract` (Independent Fork / Client Handoff):**
     - Generates an independent `library_id` (`split_parent_library_id = None` lineage detached) suitable for delivering a standalone client archive or splitting a multi-year monolith into separate yearly Libraries.
     - Optional `--prune-source` (requires explicit confirmation + `--dry-run` review first) emits `CatalogOp::DeleteAsset` tombstones or removes extracted entries from the parent `Library` **only after** the target sub-`Library` passes integrity verification (`mud lib status --verify` / `blake3` check).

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

| Lifecycle Operation | CLI (`mud lib` + `mud io`) | HTTP/SSE PWA Backend (`mud ui --web`) |
| :--- | :--- | :--- |
| **Init / Open / Clone / Status / Doctor** | `mud lib {init [from-uri], status [--verify]}` (`--json`), `mud doctor` | `GET /api/library/status`, `POST /api/library/{init,open}` |
| **Onboard Import & Convert** | `mud lib convert <src> --inspect`, `mud lib convert <src> <dst> --dry-run`, `mud lib import <path>` | `POST /api/library/import` (Lightroom/folder/catalog), `POST /api/catalog/{open,convert}` |
| **Remote & Sync (`mirror` / `gc`)** | `mud lib remote {add, ls, rm}`, `mud lib sync [<remote>\|--all] [--push\|--pull\|--compact]` | `GET /api/io/repo/status`, `POST /api/io/repo/{sync,remotes}`, `DELETE /api/io/repo/remotes/:name`, `POST /api/catalog/sync` + SSE `/api/events` |
| **Migrate / Rebind Prefix** | `mud lib sync [--to-sqlite <PATH>] [--rebind-prefix <from>=<to>] --dry-run` | `POST /api/library/migrate` (`dry_run` + apply) |
| **Merge** | `mud lib sync --from <other...> [--out <target>] [--edit-conflict preserve-virtual-copy\|hlc-lww] --dry-run` | `POST /api/library/merge` (`dry_run` + apply) |
| **Split** | `mud lib sync --split-out <target> --split-query "<DSL>" --split-mode <checkout-slice\|archive-extract> --dry-run` | `POST /api/library/split` (`dry_run` + apply) |

All HTTP endpoints enforce bearer/cookie auth (`HttpOnly; SameSite=Strict; Path=/api`), `Redactor` secret scrubbing (`redact_uri_credentials`), `RelPath` path jailing, and fail-closed offline guards for destructive/migration operations in PWA mode (`specs/ui-platforms.md` §3.4–3.5).

---

## 5. Phased Rollout & Non-Goals

### Rollout Phases

- **`[P0]` Default Local SQLite `Store` & Onboarding Welcome (Landed; `PostgresCatalogStore` removed in Slice 1):**
  - Resolve `$XDG_DATA_HOME/mudroom/library.sqlite` out of the box with zero DB-server/config prerequisites (`LibraryStore` unifying `I/O` tables + `SqliteCatalogStore` + `Edit` variants/batches in SQLite `WAL + FTS5`).
  - Surface the 3-path First-Run Welcome Card (`Start Fresh`, `Clone/Connect Remote Store`, `Import Existing Catalog`) in `mudroom-ui` and `mud lib init`.
- **`[P1]` Op-Files, `O(Δ)` SQLite + `local.sqlite`, Synced `LocationDef` + Causal `EditRecipe`, `CompareView`, & Final CLI Subtraction (Slices 2–5):**
  - Slice 2: `O(Δ)` incremental SQLite UPSERTs + `local.sqlite` separation + ~350–500 LOC `ops/<actor>/<seq:012>-<blake3_32>.ndjson.gz` + 256-shard `ckpt/` (`globals.ndjson.gz`) sync engine.
  - Slice 3: CRDT v2 synced `LocationDef`/`ReplicaState` multi-path ledger (`location_defs` + `asset_replicas` in SQLite schema v5, `[library.location_aliases]` zero-event local mounts, distinct `location_id` `min_copies` counting) + atomic causal `EditRecipe`/`VariantRecipeMvr` (`base_revs`, state-based checkpoint-merge non-resurrection, `KeepA`/`KeepB`/`KeepBoth` resolution, legacy `collect_virtual_copy_conflict_events` removed).
  - Slice 4: Synced `WorkspaceDoc` views + calm `CompareView` (`Keep A / Keep B / Keep Both`) conflict UX + Web UI `Store` terminology cleanup.
  - Slice 5: Final CLI subtraction to minimal `mud {io, lib, edit, ui}` (`mud lib {init, status, remote, sync, import, export, convert, query}`), retiring `mud catalog` and `mud edit export`.
- **`[P2]` Portable Media Slice Export, Schema Auto-Migrator, & E2E Roundtrip Gates:**
  - Wire `--export-media <tier>` for travel `split` bundles (`ReadThroughMediaCache` seeding), automated backup-guarded schema migrations, and property/integration tests proving `split -> independent offline edits/culls -> merge` preserves 100% of parent and field changes without tombstoning unrelated assets.

### Non-Goals

- **No breaking renames of internal Rust crates:** `mudroom-catalog` stays intact while user-facing CLI commands expose `mud {io, lib, edit, ui}`.
- **No silent overwrites or implicit destructive pruning:** `merge` preserves conflicting concurrent edits via virtual copies by default, and `split` never deletes source assets unless `--mode archive-extract --prune-source` is explicitly confirmed after `--dry-run` and target verification.
- **No Rust code modifications in this specification:** Implementation lands in follow-on `[P0]`–`[P2]` tasks.
