---
title: Mudroom I/O View, Locations, Offline Index, Multi-Repo Sync, Watchers, & Culling
status: review
summary: I/O View state, Locations CRUD, offline path/file index, multi-repo CRDT op-file sync and read-through cache, Watcher CRUD, Ingest Composer, Photo-Mechanic-speed Culling, and shared Loupe/Detail component.
updated: 2026-12-31
---

# Mudroom `I/O` View, Locations, Offline Index, Multi-Repo Sync, Watchers, & Culling

- **Status:** `review` — Architecture, domain state model (`IoViewState`), Locations CRUD, offline path/file index, Git-model multi-repo CRDT sync, read-through media cache, Watcher CRUD, Ingest Composer, Photo-Mechanic-speed `I/O` Culling, shared `LoupeDetailView` / `CompareView` contract, and cross-platform UI/CLI parity specification ready for owner review.
- **Companion specs:** [`architecture.md`](architecture.md) (§1.1 workflow-agnostic engines vs. bundled views, §2 Step 1 single-read `1 -> N` ingest, §2 Step 2 tiered preview ladder), [`library-and-onboarding.md`](library-and-onboarding.md) (`Library` vs. `Catalog` terminology, zero-config local SQLite `Library` onboarding, and `mirror`/`migrate`/`merge`/`split` lifecycle), [`catalog-view.md`](catalog-view.md) (shared GPU-virtualized `ContactSheetGrid` reused by `I/O -> Ingest`, `I/O -> Cull`, & `Catalog`; plus **Publish from `Catalog` View** §8 consuming `mudroom-io` WAL & cloud/NAS delivery), [`ui-platforms.md`](ui-platforms.md) (`UiMode::Io`, `LayoutClass`, `RegionState`, `ScrollArea::show_rows` virtualization, credential isolation), [`adapters.md`](adapters.md) (bidirectional 6-ecosystem catalog import/sync), [`edit.md`](edit.md) (downstream edit workflows & shared loupe consumer), [`../todo.md`](../todo.md) (deferred arbitrary image transforms/pipelines and agentic culling filter provider).
- **Grounded codebase surfaces:**
  - `crates/mudroom-core/src/domain.rs` (`AssetId`, `EndpointScheme`, `EndpointUri`, `RelPath`, `CollisionPolicy`, `TransferMode`, `EntryMeta`, `EntryFingerprint`, `WatchEvent`)
  - `crates/mudroom-core/src/transform.rs` (`PathTransformConfig`, `PathTransform`, `TransformStep`, `RouteRule`)
  - `crates/mudroom-core/src/schema.rs` (`MudroomConfig`, `TransportConfig`, `CloudConfig`, `NasConfig`, `ResourcePreset`)
  - `crates/mudroom-io/src/endpoint.rs` (`SourceEndpoint`, `DestEndpoint`, `StagedSink`, `ListingResult`)
  - `crates/mudroom-io/src/watcher.rs` (`Watcher`, `WatcherHandle`, `WatchConfig`, `QuiescenceGate`)
  - `crates/mudroom-io/src/journal.rs` (`SeenStore`) & `crates/mudroom-io/src/engine.rs` (`TransportEngine`, `TransferRequest`, `BatchTransferRequest`)
  - `crates/mudroom-catalog/src/model.rs` (`LocationKey`, `LocationBinding`, `ActorId`), `crates/mudroom-catalog/src/crdt.rs` (`HlcTimestamp`, `HlcClock`, `CatalogOp`, `CatalogEvent`, `CatalogState`), `crates/mudroom-catalog/src/store.rs` (`SqliteCatalogStore`, `TransportCatalogStore`, `CatalogCheckout`, `sync`, `sync_with_events`)
  - `crates/mudroom-ui-core/src/state.rs` (`UiState`, `RouteBuilderState`), `crates/mudroom-ui-core/src/plan.rs` (`PlanPreview`), `crates/mudroom-ui-core/src/backend.rs` (`TransportUiBackend`, `TransferSnapshot`, `PoolTelemetry`), `crates/mudroom-ui-core/src/layout.rs` (`UiMode`)
  - `crates/mudroom-cli/src/io.rs` (`mud io`) & `crates/mudroom-cli/src/catalog.rs` (`mud catalog`)

---

## 1. Purpose, Core Invariants & Grounded Baseline

Photographers work across **multiple machines** (field laptop, studio workstation, tablet/phone PWA) and **intermittent storage** (SD/CFexpress cards, USB SSDs, home NAS, cloud buckets, HTTP remotes). The **`I/O` View** (`UiMode::Io`, superseding the legacy `Transport` label) is Mudroom's unified workspace for managing where files live (`Locations` CRUD), where Store state is persisted and synced (`Store & Sync`), what automated watchers are active (`Watchers` CRUD), **queued human filter/cull requests (`I/O -> Cull`)**, and **many-to-many (`M -> N`) deduplicated ingest** (`Queue -> Human Filter -> Path Transformations -> [todo.md: Image Transforms] -> M -> N Commit`).

Four foundational invariants govern this design:

1. **Strict Layering (`mudroom-ui` coordinates; engines stay workflow-agnostic):**
   - `mudroom-io`, `mudroom-catalog`, and `mudroom-edit` remain strictly **UI-, view-, and workflow-agnostic** primitives: moving/probing bytes (`mudroom-io`), storing identity/CRDT state + `LocationBinding`s + raw typed KV tags (`mudroom-catalog`), and executing non-destructive image edits (`mudroom-edit`).
   - **`mudroom-ui` (`mud ui`)** is the bundled default set of Views and owns workflow coordination across engines — deciding when to serve from local read-through cache vs. pulling bytes from online `Location`s, when to trigger opportunistic multi-repo CRDT sync, which raw KV provenance tags (`ingest|batch`, `ingest|source`, `ingest|at`) to stamp during ingest, **which KV tag bindings/hotkeys `I/O -> Cull` reads/writes (`cull|flag`, `cull|rating`, `cull|label`, custom `ns|key`)**, **how queued filter requests gate path transforms and `M -> N` transfers**, and **how the shared `LoupeDetailView` lazily escalates resolution from `< 1 ms` embedded/Smart Previews to full RAW originals**.
2. **Offline-First Visibility Across All Three Axes of `IoViewState`:**
   Even when drives are ejected, NAS shares are unreachable, or cloud tokens expire, the `I/O` View always maintains and renders:
   - **All known `Location`s** (with last-known reachability and diagnostic reason),
   - **All known paths and files per `Location`** (browsable tree with size, mtime, `blake3` when known, and sync state — even with zero underlying bytes cached locally), and
   - **All known `Location`s for each file** (every physical replica, mirror, or read-through cache entry for a file, its per-location reachability, and local cache residency tier).
3. **Read-Through Media Cache + Centralized / Mirrored Library State (Git Model):**
   - Media bytes follow a **local read-through cache + centralized/mirrored canonical store** pattern: UI/Edit/Cull workflows read from fast local cache (`EmbeddedPreview`, `SmartProxy`, or cached `FullOriginal`), transparently fetching missing bytes on demand from the highest-priority `Online` `Location` holding that file, and queueing/spooling writes durably when centralized destinations are offline.
   - Store metadata (`CatalogState`, including `.xmp` edits, ratings/flags, tags, synced `LocationDef`/`ReplicaState` multi-path ledger, causal atomic `EditRecipe`s, `WorkspaceDoc` views, and external imports such as Lightroom `.lrcat` updates) uses a **distributed CRDT op-file sync** (`mud store`): every machine operates on a local SQLite Store (`library.sqlite` rebuildable `O(Δ)` index + `local.sqlite` machine-local I/O state) and syncs (`pull` + commutative HLC/CRDT merge + `push`) immutable gzipped NDJSON op-files (`ops/<actor>/<seq:012>-<blake3_32>.ndjson.gz` + 256-shard `ckpt/` + `globals.ndjson.gz`) across **1 or more named Store remotes** over all 11 `mudroom-io` backends whenever reachable.
4. **Zero-Secret Persistence & Deferred Image/Agentic Pipelines:**
   - Credentials never touch disk in `.mudroom.toml`, location registries, repo manifests, SQLite caches, or UI state (`redact_uri_credentials` / env-var bindings / OS Keychain only).
   - Both **Agentic Culling filter providers** (automated agent filter requests on ingest/watcher queues) and **arbitrary image transforms / pipeline hooks** (`libimg` / `mudroom-edit` / external filter DAG hooks) are **explicitly deferred** to [`../todo.md`](../todo.md); no stub pipeline code or dead config fields are added in this phase.

### 1.1 Grounded Reality: Implemented Today vs. Proposed Here

| Capability | Current Status | Grounded Reality & Gap Closed by This Spec |
| :--- | :--- | :--- |
| Endpoint schemes (`file`, `http(s)`, `smb`, `sftp`, `s3`, `gs`, `az`, `gdrive`, `dropbox`, `box`, `onedrive`) & `SourceEndpoint::probe()` | **Implemented** in `mudroom-core` & `mudroom-io` | R2 and S3-compatible stores run over `s3://` with `CloudConfig.s3.endpoint`; NFS runs via OS mount `file://` (optional native `nfs://` adapter planned). Gap: no persisted named `Location` registry or offline inventory index in `IoViewState`. |
| Streaming `1 -> N` copy/move, `PathTransform`, `SeenStore` WAL, & `QuiescenceGate` watcher | **Implemented** in `mudroom-io` & `mudroom-cli` | `mud io {plan, copy, move, watch, status}` and `RouteBuilderState` / `PlanPreview` currently take **1 source -> `N` destinations** (`TransferRequest`). **Target gap:** upgrade to persisted Watcher CRUD rules, queued **human filter requests** before path transforms, and **Many-to-Many (`M -> N`)** ingest with `blake3`/fingerprint deduplication. |
| HLC/CRDT `SqliteCatalogStore`, `TransportCatalogStore`, `CatalogCheckout`, & `sync_with_events` | **Implemented** in `mudroom-catalog` (transitioning to `mud store` op-files in Slice 2) | Bidirectional CRDT sync works over `mudroom-io` remotes and SQLite files via CLI/UI; `PostgresCatalogStore` was removed in Slice 1. Slice 2 replaces `O(N)` `CatalogCheckout`/`TransportCatalogStore` with `O(Δ)` `library.sqlite` + `local.sqlite` + `ops/<actor>/<seq:012>-<blake3_32>.ndjson.gz` + 256-shard `ckpt/`. |
| `LocationKey` & `LocationBinding` per `AssetId` | **Implemented** in `mudroom-catalog` | `CatalogState` tracks per-asset `LocationBinding`s (`(asset_id, endpoint_uri, rel_path, present, byte_len, mtime_ns, sidecar_path, sidecar_blake3)`). Gap: needs pre-hash uningested path indexing (`IndexedFileRecord`) and unified per-file replica + cache-residency projection in `IoViewState`. |
| `I/O` View (`UiMode::Io`), `Locations`, `Watchers`, `Ingest`, `Cull`, `Repos & Sync`, & read-through media cache | **Proposed** (`[P0]`–`[P2]`) | Replaces legacy `UiMode::Transport` with a 5-subtab `I/O` workspace wired identically across native desktop, mobile, and `wasm32` PWA (`RemoteHttpBackend`), including Photo-Mechanic-speed culling and the shared `LoupeDetailView` / `CompareView` component. |

---

## 2. Core `I/O` View State Model (`IoViewState`)

To guarantee that the UI, CLI, and `wasm32` PWA render the exact same view of Locations, files, replicas, cache residency, watchers, culling queues, and library repos without UI-thread I/O, `mudroom-ui-core` maintains a pure, serializable `IoViewState` snapshot populated asynchronously by `LocalBackend` or `RemoteHttpBackend` (`/api/io/*`):

```text
IoViewState
├── locations: BTreeMap<LocationId, LocationRecord>          // 1) All known Locations (online or offline)
├── location_files: BTreeMap<LocationId, LocationInventory>  // 2) All known paths/files per Location (even w/o bytes)
├── asset_replicas: BTreeMap<AssetId, AssetLocationsView>    // 3) All known Locations & cache residency per file
├── repos: BTreeMap<RepoName, RepoRemoteStatus>              // Git-model library remotes (origin + mirrors)
├── media_cache: ReadThroughCacheStatus                      // Local cache usage, pins, pending write-back queue
├── watchers: BTreeMap<WatcherId, WatcherRecord>             // Persisted Watcher CRUD specs + live runtime state
├── ingest: IngestComposerState                              // RouteBuilderState + PlanPreview + TransferSnapshot
└── cull: IoCullWorkspaceState                               // View-owned cull scope, KV hotkey bindings, & shared Loupe/Compare state
```

### 2.1 The Three Required Data Projections

1. **All Known Locations (`LocationRecord`):**
   Every named storage endpoint registered by the user, imported from `.mudroom.toml` / catalog `LocationBinding`s, or auto-discovered as a removable volume stays visible in `IoViewState.locations` regardless of current connectivity.
   - Fields: `id: LocationId`, `name` (e.g. `"EOS R5 CFexpress"`, `"Studio NVMe"`, `"Home NAS"`, `"Archive R2"`), `kind` (`LocalDisk | RemovableMedia | Nas | Cloud | Http`), `uri` (redacted `EndpointUri`), `volume_identity` (optional OS volume UUID / label for removable drives so mount-point changes like `/Volumes/EOS_DIGITAL` vs `/media/user/EOS_DIGITAL` match the same `LocationId`), `role` (`SourceOnly | WorkingStore | Archive | Mirror` — note this Location-level CRUD role is distinct from per-binding artifact roles such as `Original`/`BackupCopy`/`SmartPreview`/`PreviewCache` in `mudroom-catalog`), `auth_binding` (env-var name or Keychain key alias; never raw secrets), `cloud` / `nas` non-secret config, `reachability: ReachabilityState`, `last_online_ms`, `indexed_file_count`, `indexed_total_bytes`.
   - `ReachabilityState`:
     - `Online { latency_ms: Option<u32>, free_bytes: Option<u64>, checked_at_ms: i64 }`
     - `Offline { last_seen_ms: Option<i64>, reason: String }`
     - `Degraded { latency_ms: u32, error: String }`
     - `AuthNeeded { hint: String }`

2. **All Known Paths & Files Per Location (`LocationInventory` & `IndexedFileRecord`):**
   Even when a Location is `Offline` (or only metadata headers have been listed without downloading RAW payloads), `IoViewState.location_files[location_id]` exposes the last-known directory tree and file records persisted in local SQLite (`location_index` table + per-asset `LocationBinding`s in `CatalogState`).
   - Per-file record (`IndexedFileRecord`):
     - `rel_path: RelPath`
     - `byte_len: Option<u64>`
     - `mtime_ns: Option<i64>`
     - `etag: Option<String>`
     - `asset_id: Option<AssetId>` (`blake3` digest once ingested/hashed; `None` for unhashed discovered entries)
     - `sidecar_path: Option<RelPath>` & `sidecar_blake3: Option<AssetId>`
     - `presence: LocationPresence` (`PresentLastScan | MissingOnLastScan | Tombstoned | PendingUpload | Unverified`)
     - `last_seen_ms: i64`
   - **Virtualization invariant:** Inventories can hold `100,000+` paths per Location; the UI renders directory/flat views exclusively via `egui::ScrollArea::show_rows` (zero `.take(...)` caps) and prefix/extension/search filtering in `mudroom-ui-core` / SQLite FTS.

3. **All Known Locations & Cache Residency Per File (`AssetLocationsView`):**
   Selecting any file in `I/O` (or inspecting an asset from `Catalog` / `Search` / `Edit`) projects **every known Location where that file exists**, merged from `CatalogState` `LocationBinding`s (CRDT-synced across all machines) plus local `location_index` scans and local read-through cache state:
   - `asset_id: Option<AssetId>` (or `(location_id, rel_path)` fallback before hashing)
   - `primary_name: String` & `byte_len: Option<u64>`
   - `replicas: Vec<FileLocationRef>` — each entry contains:
     - `location_id: LocationId`, `location_name: String`, `endpoint_uri: EndpointUri`, `rel_path: RelPath`
     - `reachability: ReachabilityState` (live reachability of that Location on *this* machine)
     - `presence: LocationPresence` (`PresentLastScan | MissingOnLastScan | Tombstoned | PendingUpload | Unverified`)
     - `machine_hint: Option<ActorId>` (helpful when a `file://` Location belongs to another machine's local NVMe!)
   - `cache_residency: CacheResidency` — local machine's read-through media cache state for this `AssetId` (where `CacheSlotState` is `Absent | Cached { bytes, path: Option<PathBuf>, cached_at_ms } | Pinned { bytes, path: Option<PathBuf>, cached_at_ms } | Streaming { pct }`):
     - `embedded_preview: CacheSlotState`
     - `smart_proxy_512: CacheSlotState`
     - `smart_proxy_2048: CacheSlotState`
     - `full_original: CacheSlotState`
   - **Actionability while offline:** If `full_original` is `Absent` locally and every replica holding `full_original` is `Offline`, the UI explicitly lists which offline Locations own the bytes (e.g., `"Original on Studio NVMe (machine:studio-mac, Offline) & Home NAS (Offline)"`) while continuing to serve cached `SmartProxy` / `EmbeddedPreview` tiers seamlessly.

---

## 3. Locations CRUD & Offline Path/File Index

### 3.1 Supported Backends & Discovery

`LocationRecord` builds directly on `EndpointScheme` (`crates/mudroom-core/src/domain.rs`) and `mudroom-io`:

| Category | Schemes / Mechanisms | Notes |
| :--- | :--- | :--- |
| **Local & Removable** | `file://` | Local NVMe/SSD/HDD directories plus removable SD/CFexpress/USB volumes. Removable Locations store optional `volume_uuid` / `volume_label` hints so re-plugging across supported desktop/mobile hosts rebinds automatically. |
| **NAS** | `smb://`, `sftp://`, OS-mounted NFS (`file://`) | Direct user-space SMB/SFTP via `mudroom-io` (`NasConfig`), plus NFS/FUSE mounts tracked as `file://` Locations (native `nfs://` optional follow-on). |
| **Cloud Object & Drive** | `s3://` (incl. Cloudflare R2 / MinIO via `CloudConfig.s3.endpoint`), `gs://`, `az://`, `gdrive://`, `dropbox://`, `box://`, `onedrive://` | Unified `SourceEndpoint` / `DestEndpoint` traits; credentials supplied strictly via env vars or OS Keychain/Keystore. |
| **HTTP(S)** | `http://`, `https://` | Read-only or WebDAV/signed-URL sources with bounded `Range` header probing (`preview-remote`). |

### 3.2 Locations CRUD Contract

| Operation | UI (`I/O -> Locations`) & CLI (`mud io locations ...`) Behavior | Safety & Persistence Invariants |
| :--- | :--- | :--- |
| **Create (`add`)** | Create named Location (`name`, `uri`, `kind`, `role`, optional `volume_uuid`, `cloud`/`nas` tuning, `auth_binding`). Runs non-blocking `probe()` to classify initial `ReachabilityState`. Optionally kicks off an initial background index scan (`scan`). | Validates `EndpointUri::parse`; rejects embedded plaintext credentials in persisted fields (`scrub_uri_userinfo_password` + `validate_env_name`). |
| **Read (`list`, `show`, `tree`, `probe`, `where`)** | Always renders **all** registered Locations (including `Offline`, `Degraded`, `AuthNeeded`). Clicking any Location opens its persisted path/file tree (`LocationInventory`), even when offline. `Probe` / `Scan` refreshes reachability and diffs `LocationInventory` in background worker threads. | Probing and directory scans NEVER run on the UI thread; missing drives preserve their last-known `LocationInventory` marked `Offline` rather than clearing cached entries. |
| **Update (`update` / `rebind`)** | Rename display label, change `role`, adjust `auth_binding`, update `NasConfig`/`CloudConfig`, or rebind mount path / `volume_uuid` when a drive moves. | Updating a Location's `EndpointUri` or `volume_uuid` preserves historical `LocationInventory` or offers explicit path migration without touching remote media bytes. |
| **Delete (`remove`)** | Remove a Location registration from the registry (guarded if active Watchers reference it: prompts to reassign or disable bound Watchers first). | **Non-destructive by default:** deleting a Location removes Mudroom's local registration and cached index rows; it **NEVER** deletes files on the underlying disk, NAS, or cloud bucket. |

### 3.3 Offline Path/File Index Maintenance & Cross-Machine Sharing

- **Local Inventory Cache (`location_index`):** Every `SourceEndpoint::list(etag)` scan updates the local SQLite `location_index` table (`(location_id, rel_path) -> (byte_len, mtime_ns, etag, asset_id, last_seen_ms, present)`). Using `etag` / `If-None-Match` (`ListingResult::NotModified`), re-indexing cloud/HTTP Locations skips unchanged listings.
- **Catalog-Synced `LocationBinding`s:** Whenever files are ingested, hashed, or imported from an external catalog (e.g., `.lrcat`), `mudroom-catalog` emits `CatalogOp::UpsertLocation` events keyed by `(AssetId, EndpointUri, RelPath)`. Those bindings sync across all machines via the Git-model CRDT log, so **Machine B knows every file's Locations (including Machine A's local drives, NAS paths, and cloud keys) even when Machine B has never mounted those drives**.
- **Scope separation:** Local unhashed directory scans of an un-ingested scratch folder live in the machine-local `location_index` SQLite cache (avoiding bloating the shared library CRDT log with transient OS junk), while indexed/ingested catalog assets publish canonical `LocationBinding`s to the shared CRDT log.

---

## 4. Multi-Machine / Multi-Repo Library Sync & Read-Through Cache (Git Model)

Mudroom separates **Library Metadata State** (the unified persistent state holding **`I/O`** `LocationBinding`s/watchers + **`Catalog`** hierarchical many-to-many tags/collections + **`Edit`** variants/recipes — unlike Lightroom's conflated Catalog; see [`library-and-onboarding.md`](library-and-onboarding.md)) from **Media Byte Payloads** (large RAWs/proxies, cached read-through locally and stored in centralized/mirrored media Locations).

### 4.1 Multi-Repo Library Topology (Git Model)

```text
  Machine A (Field Laptop)                     Machine B (Studio Workstation)
  ┌───────────────────────────┐                ┌───────────────────────────┐
  │ Local Store (Machine A)   │                │ Local Store (Machine B)   │
  │  • library.sqlite (O(Δ))  │                │  • library.sqlite (O(Δ))  │
  │  • local.sqlite (I/O)     │                │  • local.sqlite (I/O)     │
  │  • ops/<actorA>/*.ndjson.gz│               │  • ops/<actorB>/*.ndjson.gz│
  │  • remotes[]              │                │  • remotes[]              │
  └──────┬─────────────┬──────┘                └──────┬─────────────┬──────┘
         │             │                              │             │
         │ auto-sync   │ auto-sync (on reachability)  │ auto-sync   │
         ▼             ▼                              ▼             ▼
  ┌──────────────┐    ┌────────────────────────┐     ┌───────────────────┐
  │ origin (NAS) │    │ mirror-usb (Bundle)    │◄───►│ mirror-s3 (Cloud) │
  │ ops/ + ckpt/ │    │ ops/ + ckpt/           │sync │ ops/ + ckpt/      │
  │ smb://nas/st │    │ file:///Volumes/Shuttle│     │ s3://store-mirror │
  └──────────────┘    └────────────────────────┘     └───────────────────┘
```

Each machine maintains a local Store configured with **1 or more named `RepoRemote`s** (`mud store remote`):

```rust
pub struct RepoRemote {
    pub name: String,                  // e.g. "origin", "nas-mirror", "cloud-mirror"
    pub catalog_id: String,            // Must match Store catalog_id
    pub kind: RepoBackendKind,         // TransportBundle | SqliteReplica
    pub redacted_uri: String,          // Credentials scrubbed; password/token via env or Keychain
    pub auth_env: Option<String>,      // e.g. "MUDROOM_REMOTE_TOKEN"
    pub role: RepoRole,                // PrimaryHub | ReadWriteMirror | ReadOnlyMirror
    pub auto_sync: bool,               // Opportunistic pull+merge+push when reachable
    pub priority: u16,                 // Sync preference order when multiple remotes are online
}
```

- **`PrimaryHub` (primary `mudroom-io` Store remote):** Shared studio or primary NAS/cloud remote (`ops/` + `ckpt/`).
- **`ReadWriteMirror` (`mudroom-io` on `smb://`, `sftp://`, `s3://`, `gs://`, `file://` USB shuttle):** Full `ops/` + `ckpt/` CRDT mirror (`ops/<actor>/<seq:012>-<blake3_32>.ndjson.gz` + 256-shard `ckpt/` + `globals.ndjson.gz`) that accepts pushes when another remote is unreachable and reconciles via immutable op-files (relaying uncompacted peer `ops/` files verbatim with `CollisionPolicy::SkipIfSameHash`).
- **`ReadOnlyMirror`:** Pull-only replica for field/mobile devices or backup verification.
- **Per-Remote Watermarks & Contiguous Sequences:** Each remote tracks per-actor contiguous sequence numbers (`seq`), ahead/behind lag, **Last Synced At**, and **Sync Health** (`Synced | Ahead | Behind | Diverged | Offline | AuthNeeded | Error`).

### 4.2 Append-Only Op-File Sync Protocol & CRDT Convergence (Zero Split-Brain)

Syncing with any reachable `RepoRemote` executes a deterministic, idempotent 4-step pipeline over `mudroom-io` (`open_staged` + `list` + `remove`):

1. **`pull`:** Call `SourceEndpoint::list(if_none_match)`. On fresh clone (or if remote GC pruned older `ops/` files), download the newest complete `ckpt/<actor>/<ts_ms>/manifest.json` + `globals.ndjson.gz` + `shard_00..ff.ndjson.gz`, verify `blake3`, and state-merge into `library.sqlite`. Then fetch unseen `ops/<actor>/<seq:012>-<blake3_32>.ndjson.gz` with `seq > local_contiguous_seq[actor]`, verify `blake3`, decompress, and apply incrementally (`O(Δ)` UPSERTs) into `library.sqlite`.
2. **Commutative CRDT `merge`:** Apply pulled events into `CatalogState` / `library.sqlite`. Because every `CatalogOp` is governed by `HlcTimestamp(wall_ms, logical, actor_id)` (LWW per field/tag/location register, per-item LWW register with `None` tombstone for `CollectionCrdt`, and causal `base_revs` multi-value registers for `EditRecipe`), merges are **associative, commutative, and idempotent**:
   - Syncing `Machine A <-> mirror-nas`, then `mirror-nas <-> origin`, then `Machine B <-> origin` produces the **bit-for-bit identical materialized `CatalogState`** regardless of sync order or temporary partitions.
   - **External catalog updates (e.g., Lightroom `.lrcat`):** When a user runs an import/update from `.lrcat` (or Capture One / darktable / digiKam / Photo Mechanic / Apple Photos via `specs/adapters.md`) on Machine A, the adapter emits deterministic HLC `CatalogEvent`s **only for newly added or changed fields** (skipping untouched fields so re-importing an unchanged `.lrcat` never bumps HLC timestamps or clobbers Machine B's concurrent edits on the same field). Those events replicate cleanly through `origin` and mirrors to Machine B without overwriting concurrent edits on unrelated photos or fields on Machine B.
   - **`.xmp` file conflict handling:** If an `.xmp` sidecar on disk was mutated externally while offline (detected via `sidecar_blake3`), the 3-way sidecar check surfaces `RegionState::ConflictReview` rather than silently clobbering either copy.
3. **`push` (unless `ReadOnlyMirror`):** Compress unflushed local events into `ops/<actor_id>/<seq:012>-<blake3_32>.ndjson.gz`, scan `list()` for same-`(actor_id, seq)` hash mismatches (failing closed and minting a fresh `actor_id` + re-stamping unpushed ops on collision), upload via `DestEndpoint::open_staged` (`CollisionPolicy::Fail` / `SkipIfSameHash`), and advance local `seq` + prune flushed `catalog_events` after checkpointing.
4. **Commit Watermarks & Incremental Index Update:** Each local mutation commits atomically to `library.sqlite` (`O(Δ)` touched-row UPSERT + `catalog_events` outbox) inside a single SQLite WAL transaction, and remote `pull`/`push` updates `library.sqlite` incrementally without `O(N)` full-table wipes. Periodic `gc` writes `ckpt/<actor>/<ts_ms>/` (`globals.ndjson.gz` + 256 asset shards + `manifest.json` written LAST with `covered_seq` and `covered_watermarks`) and removes superseded `ops/` files after a grace window via `SourceEndpoint::remove`.

### 4.3 Opportunistic Auto-Sync Coordinator

- **Trigger sources:**
  1. **Startup & Repo Reachability Transition:** Whenever a configured `RepoRemote` transitions `Offline -> Online` (network reconnect, VPN up, NAS mount, USB shuttle plugged in).
  2. **Local Mutation Debounce:** After local catalog mutations (e.g., ingest completion, cull/rating pass, `.lrcat` import) settle for a short debounce (`~1–2 s`), push to all `Online` `auto_sync` remotes.
  3. **Adaptive Background Poll:** Gentle jittered interval (`30–120 s` when app active, exponential backoff on failures, paused on metered mobile connections unless `sync_on_metered = true`).
- **Mirror Catch-Up & Fan-Out:** If `origin` was `Offline` while `Machine A` pushed to `nas-mirror`, as soon as `Machine A` (or `Machine B` / a headless sync agent) can reach both `nas-mirror` and `origin`, it pulls from `nas-mirror` and pushes to `origin`, healing the mirror lag transparently.
- **Explicit Controls:** UI `Repos & Sync` panel always exposes `Sync All`, per-repo `Fetch`, `Push`, `Sync`, `Verify`, `Add Repo`, `Edit`, `Remove`, and `Auto-Sync` toggle.

### 4.4 Read-Through Media Cache & Centralized Write-Back

Catalog sync guarantees metadata is everywhere; the **Read-Through Media Cache** guarantees fast browsing/editing even when RAW originals live on a remote NAS/cloud or another machine's disk:

- **Read Path (Cache-Aside / Read-Through):**
  1. A View (`I/O`, `Catalog`, `Search`, `People`, or `Edit`) requests `(AssetId, RequestedTier)` where `RequestedTier` is `EmbeddedPreview | SmartProxy512 | SmartProxy2048 | FullOriginal` (per [`architecture.md`](architecture.md) §1.1).
  2. `LocalBackend` checks the local `ReadThroughMediaCache` directory (`cache_root/<blake3_prefix>/<asset_id>.<tier>`). On hit, it updates LRU access metadata and returns immediately.
  3. On miss, `mudroom-ui`'s cache coordinator consults `IoViewState.asset_replicas[asset_id]`, filters for `Online` `Location`s with `presence == PresentLastScan`, and ranks them by locality/cost (`LocalDisk` -> `RemovableMedia` -> `Nas` -> `Http` -> `Cloud`).
  4. `mudroom-io` streams the requested byte range (for `EmbeddedPreview`) or object into a temp staging file, verifies `blake3` (for `FullOriginal`), promotes atomically into `ReadThroughMediaCache`, enforces `max_cache_bytes` LRU eviction (never evicting `Pinned` items or active `Edit` selection), and notifies the UI.
  5. If **no** replica Location is currently `Online` on this machine, the request returns `CacheMissOffline { known_locations: Vec<FileLocationRef> }` so the UI shows an informative offline badge with the exact Location names rather than a broken image.
- **Write Path (Centralized Write-Through + Offline Spool):**
  - When ingesting or generating `SmartProxy` / `.xmp` artifacts while a centralized destination Location (e.g., `Home NAS`, `Archive S3`) is `Online`, `mudroom-io` writes through via `MultiSink` tee immediately.
  - When centralized destination Locations are `Offline` (e.g., field shoot on a laptop with only local NVMe online), the Ingest route commits locally, marks the centralized Location as `PendingUpload` in the durable `WalUploadQueue`, and **transparently drains pending uploads** via `mudroom-io` when the centralized Location returns `Online` (verifying `blake3` and flipping `LocationBinding.present = true` in the CRDT log). The same workflow-agnostic `mudroom-io` fetch + `WalUploadQueue` transport primitives also power **Publish from `Catalog` View** ([`catalog-view.md`](catalog-view.md) §8) and `mud io publish`.

---

## 5. Watchers CRUD & Configuration

### 5.1 Watcher Specification (`WatcherSpec`)

Watchers automate ingest from `1+` bound Source `Location`s (`source_location_ids`) to `1+` Destination `Location`s (`dest_location_ids`), evolving `mudroom-io::Watcher` (`WatchConfig`, `QuiescenceGate`, `SeenStore`) from a one-off CLI process into persisted, UI-manageable rules:

```rust
pub enum WatcherTriggerMode {
    /// Scan & queue/ingest once whenever a bound Source Location transitions Offline -> Online
    /// (ideal for SD/CFexpress card readers and removable USB SSDs).
    OnMount,
    /// Continuous filesystem `notify` (local `file://`) or bounded polling (NAS/cloud)
    /// while the Source Location is Online.
    Continuous,
}

pub enum IngestFilterMode {
    /// Enqueue discovered files into `I/O -> Cull` as a pending filter request
    /// (Human culling now; Agentic culling provider deferred to `todo.md`) so
    /// path transformations and M -> N destinations run only on passing items.
    QueueHumanFilter,
    /// Skip interactive filter and run path transformations + M -> N commit immediately.
    Immediate,
}

pub enum WatcherRunState {
    Active,
    Paused,
    WaitingForLocation, // Bound Source Location is currently Offline
    AwaitingFilter,     // Batch queued for human filter in `I/O -> Cull`
    Draining,           // Transfer batch in flight
    Error { message: String },
}

pub struct WatcherSource {
    pub location_id: LocationId,
    pub subpath: Option<RelPath>,
}

pub struct WatcherSpec {
    pub id: WatcherId,
    pub name: String,
    pub enabled: bool,
    pub sources: Vec<WatcherSource>,       // 1+ source Locations + optional per-source subpath
    pub trigger_mode: WatcherTriggerMode,
    pub filter_mode: IngestFilterMode,      // Default: QueueHumanFilter (or Immediate)
    pub quiescence_ms: u64,                 // Default: 500 ms (QuiescenceGate)
    pub poll_interval_ms: u64,              // Default: 2000 ms (for remote/fallback polling)
    pub emit_initial: bool,                 // True: queue/ingest unseen existing files; False: new arrivals only
    pub mode: TransferMode,                 // Copy | Move (Move deletes source only after ALL dests commit)
    pub dest_location_ids: Vec<LocationId>, // 1+ destination Locations
    pub path_transform: PathTransformConfig, // template, transforms, routes, ignore globs, CollisionPolicy
    pub stamp_ingest_tags: bool,            // Stamps raw KV tags: ingest|batch, ingest|source, ingest|at
    pub resource_preset: ResourcePreset,      // Quiet | Balanced | Ludicrous
}
```

### 5.2 Watchers CRUD & Runtime Behavior

- **Create / Edit / Duplicate / Delete:** Full CRUD in `I/O -> Watchers` (and `mud io watchers {list, add, show, update, pause, resume, run-once, remove}`, keeping legacy `mud io watch <src> <dests...>` unambiguous in `clap`). Editing an active watcher cleanly restarts its `WatcherHandle` with the updated `WatchConfig` and `PathTransformConfig` while preserving `SeenStore` history so already-ingested `(uri, key, size, mtime, etag)` entries are not duplicated.
- **Mount-Aware Lifecycle & Filter Queue Integration:**
  - `OnMount` watchers fire once per `Offline -> Online` transition (latched per mount epoch until unmount/remount so an idle card never re-triggers in a loop), transitioning `WaitingForLocation -> AwaitingFilter` (when `filter_mode == QueueHumanFilter`) or `WaitingForLocation -> Draining -> WaitingForLocation` (when `Immediate`), while honoring `quiescence_ms` and `ignore` globs (`*.THM`, `.DS_Store`, `*.tmp`).
  - `Continuous` watchers use OS `RecommendedWatcher` (`notify`) on `file://` Locations and `SourceEndpoint::list` polling on NAS/cloud Locations, gated by `QuiescenceGate` so partially written tethered/FTP files are never queued or ingested mid-write.
- **Workflow-Agnostic Tag Stamping ([`architecture.md`](architecture.md) §1.1):** When `stamp_ingest_tags` is enabled, the `mudroom-ui` / CLI watcher coordinator calls `mudroom-catalog` to record raw, view-agnostic KV provenance tags (`ingest|batch`, `ingest|source`, `ingest|at`, `ingest|watcher_id`) — never hardcoded UI buckets (`Inbox`, `Previous Import`).
- **Controls & Observability:** Per-watcher row displays `WatcherRunState`, bound `Sources -> Dests` badges, `filter_mode` pill (`Human Filter` / `Immediate`), `quiescence_ms`, `Copy`/`Move` pill, live queue depth, `processed / skipped / failed` counters, `last_triggered_at`, and `Pause` / `Resume` / `Run Scan Now` / `Cull Queued` / `Edit` / `Delete` actions (with explicit confirmation when `mode == Move` or deleting a watcher). When `mode == Move` and any destination Location is `Offline` (spooled via `WalUploadQueue`), source deletion **MUST NOT** execute until every destination commits and verifies `blake3` (and UI disables `Move` unless all destinations are online or explicitly warns that source deletion awaits spool drain).

---

## 6. Many-to-Many (`M -> N`) Ingest Composer, Filter Queue, & Deduplicated Transfer

**End-to-End Pipeline Order:**

```text
Manual / Watcher Import
  └─> 1. Queue Filter Request (Human Cull now; Agentic Cull provider in todo.md)
        └─> 2. Apply Filter (I/O -> Cull: Photo-Mechanic-speed triage; e.g. Picks only)
              └─> 3. Path Transformations (PathTransformConfig, 0 ms PlanPreview)
                    └─> 4. [todo.md: Image Transforms / DAG pipelines]
                          └─> 5. Many-to-Many (M -> N) Commit (blake3 dedup + WAL)
```

> **Grounded Baseline Note (`1 -> N` today vs. `M -> N` target spec):** Today `mudroom-io::TransportEngine` (`TransferRequest`) and `RouteBuilderState` (`crates/mudroom-ui-core/src/state.rs`) accept **1 source -> `N` destinations** (`1 -> N`). This spec upgrades the target contract to **Many-to-Many (`M -> N`)** (`MultiSourceTransferRequest` / `IoRouteBuilderState` with `M` sources -> `N` destinations) coordinated by `mudroom-ui` / `mudroom-io` with content-hash deduplication.

The **Ingest Composer** (`I/O -> Ingest`) upgrades `RouteBuilderState` (`crates/mudroom-ui-core/src/state.rs`) to work seamlessly with **both** registered `Location`s and ad-hoc `EndpointUri`s:

1. **Multi-Source Selection (`M` Sources -> Filter Request Queue):**
   - Pick **`1..M` registered `Location`s** (e.g., two CFexpress cards + a tethered folder, or paste `EndpointUri`s / pick directories via `PlatformFileBridge`), optional subpaths, and optional pre-selected file subsets from `Locations`.
   - Choose whether to **Queue Human Filter first** (`QueueHumanFilter`, opening directly in `I/O -> Cull` before running path transforms and committing transfers) or **Bypass Filter (`Immediate`)**.
   - If any required Source `Location` is `Offline`, the composer shows `RegionState::OfflineStale` and allows drafting/saving the route or converting it into a Watcher, while disabling `Start Transfer` for offline sources until `Online`.
2. **Multi-Destination Fan-Out (`M -> N` Copy / Move with `blake3` Deduplication):**
   - Add/reorder `1..N` Destination `Location`s (e.g., `Studio NVMe` + `Home NAS` + `Archive S3`), choose `Copy` vs. `Move` (confirming `Move` deletes each source file only after *all* destinations commit and verify `blake3`), and optionally enable offline spooling (`WalUploadQueue`) if a secondary destination is currently `Offline` (**safety invariant:** when `mode == Move`, source removal never runs while any destination remains spooled in `WalUploadQueue`, or `Move` is disallowed until all destinations are online).
   - **Cross-Source `blake3` / Fingerprint Deduplication:** Overlapping cards or backup folders across the `M` sources are pre-bucketed by `byte_len` (never skipping a transfer or deleting a source on `(byte_len, mtime_ns)` alone, so re-copied backups with shifted mtimes still dedup) and deduplicated authoritatively by streaming `blake3` digest (against both the current batch's seen-hash set and `SeenStore` / destination index) so identical bytes across `M` sources are transferred **once** to each of the `N` destinations. In `Move` mode, a deduplicated duplicate source file is removed **only after** its `blake3` matches a committed copy on **all `N` destinations**.
3. **Deterministic Path Transformations (`0 ms` Live Preview — Post-Filter):**
   - After the filter step narrows the candidate set (or across all candidates when `Immediate`), configure `PathTransformConfig`: `template` (e.g., `{yyyy}/{mm}/{dd}/{camera}/{stem}.{ext_lower}`), ordered `TransformStep`s (`Lower`, `Upper`, `Slugify`, `StripPrefix`, `RegexReplace`), per-extension `RouteRule`s, `ignore` globs, and `CollisionPolicy` (`SkipIfSameHash`, `AutoSuffix`, `Overwrite`, `Fail`).
   - Every keystroke recomputes `PlanPreview` at `0 ms` in `mudroom-ui-core` (for both sample entries and live scanned/filtered source entries).
4. **Dry-Run Plan Review & Durable WAL Execution:**
   - Clicking `Dry-Run Plan` runs multi-source planning against the live `M` Source & `N` Destination endpoints without writing bytes, rendering a virtualized `ScrollArea::show_rows` table of `(source_location, source_rel -> resolved_dest_rel, dedup_status, action, byte_len)` plus dedup/conflict/ignore summaries.
   - Clicking `Start Ingest` executes single-read-per-unique-file `MultiSink` tee transfers backed by SQLite WAL (`SeenStore` + per-dest commit journal), reporting live `TransferSnapshot` & `PoolTelemetry` (`SlabPool` buffer availability, `reflink`/copy-path counters, `RateLimiter` throughput/IOPS; optional `[P1]` stage breakdown for source-read, hash/parse, dest-write, and catalog-commit) at `PROGRESS_COALESCE_INTERVAL_MS` (`33 ms`), with crash-safe `Resume` and `Cancel`.
5. **Deferred Agentic Culling & Arbitrary Image Transforms (`../todo.md`):**
   - **Agentic Culling filter providers** (automated agent proposals feeding the filter queue) and **post-filter / inline image transform pipelines** (`libimg` / `mudroom-edit` / filter DAG hooks on Ingest routes and Watchers) are intentionally omitted here and tracked in [`../todo.md`](../todo.md).

---

## 7. Photo-Mechanic-Speed Culling in `I/O`, Shared `LoupeDetailView`, & Lazy Resolution

Manual and watcher imports enqueue a **filter/cull request** (`CullFilterRequest`) so photographers can triage a memory card, hot-watched folder, or multi-source import at **Photo Mechanic speed** **before** committing path transformations and `M -> N` transfers — or compare burst frames at `1:1` sharpness directly inside the `I/O` View. Mudroom delivers this inside `I/O -> Cull` while factoring out **one shared GPU `LoupeDetailView` / `CompareView` component** reused identically by both `I/O -> Cull` and `Edit` (zero duplicate loupe implementations).

Consistent with [`architecture.md`](architecture.md) §1.1, `mudroom-io`, `mudroom-catalog`, and `mudroom-edit` stay strictly workflow-agnostic: **`mudroom-ui` (`I/O -> Cull` and `Edit`) owns the filter-request queue, all tag/hotkey bindings, culling navigation flows, and lazy resolution escalation policies.**

### 7.1 `I/O -> Cull` Surface, Queued Filter Requests & Photo-Mechanic Ergonomics

1. **Queued Filter Requests & Zero-Wait Scope (`Human` now; `Agentic` in `../todo.md`):**
   - `IoCullWorkspaceState` manages a clean **Filter Request Queue** (`Vec<CullFilterRequest>`) populated automatically by:
     - **Watcher imports** (`filter_mode == QueueHumanFilter`),
     - **Manual Ingest drafts** (`M` sources queued for pre-transfer cull), or
     - **Direct browsing** over any mounted/cached `Location`, subpath, or `SmartPredicate` selection (`IndexedFileRecord` entries even prior to full catalog ingest or hashing).
   - Once the user finishes their fast Photo-Mechanic pass in `I/O -> Cull`, clicking **`Apply Filter -> Transform & Ingest`** passes the filtered subset (`flag:pick` / `rating >= k` / selected items) straight into Step 3 (`PathTransformConfig` -> `M -> N` commit) so rejected shots never trigger path transforms or waste destination I/O.
   - Switching between **Contact Sheet (`G`)**, **Full-Frame Loupe (`Space` / `Enter`)**, and **2-Up / N-Up Compare (`C`)** keeps selection and scroll index synchronized at `0 ms` with zero modal reload.
2. **Instant Contact Sheet (Shared `ContactSheetGrid`, `< 1 ms` Embedded Decode + Virtualized Grid):**
   - `I/O -> Cull` (and `I/O -> Ingest` staged thumbnail view) renders the exact **shared `ContactSheetGrid`** component specified in [`catalog-view.md`](catalog-view.md) §2 (also shared identically by `Catalog` Browser — zero duplicate grid widgets). Thumbnails extract the camera's embedded JPEG/thumbnail via `libimg-raw` (`extract_raw_preview`) and decode with `libimg-codec` DCT shrink-on-load (`decode_jpeg_scaled` at `Quarter`/`Eighth` scale, zero full-frame intermediate allocation), rendered through a virtualized `egui::ScrollArea::show_rows` grid (`O(visible_rows)` frame build, `<= 2 ms` CPU time for `100,000+` files).
   - Optional non-blocking cull telemetry badges (focus score, clipped-highlight %, burst cluster ID from `libimg_ops::compute_cull_telemetry`) stream asynchronously in the background and never delay thumbnail paint or keyboard advance.
3. **Keyboard-First Photo Mechanic Ergonomics & View-Owned KV Tag Bindings:**
   - Single-key triage mutates UI state optimistically at `0 ms` (with instant `Undo` and coalesced background `CatalogOp` / `.xmp` writes via `LocalBackend` or `RemoteHttpBackend` for cataloged assets; when culling unhashed `IndexedFileRecord`s prior to `M -> N` commit, `cull|*` decisions stage on the `CullFilterRequest` keyed by `(LocationId, RelPath)` and emit `CatalogOp`s once hashed/committed so rejected shots never pollute the catalog) and optionally auto-advances to the next frame (`auto_advance: bool`, Photo Mechanic default `true` in single-frame Loupe):

   | Key / Gesture | Default `I/O -> Cull` Action | View-Owned `mudroom-catalog` KV Binding (View-Declared, Never Hardcoded in `catalog`) |
   |---|---|---|
   | `→` / `←` / `↑` / `↓` (or swipe) | Instant frame advance / retreat | Updates `active_index` & increments `frame_epoch` (`0 ms` non-blocking) |
   | `P` / `X` / `U` | Pick / Reject / Unflag | `cull\|flag` = `"pick"` / `"reject"` / `None` (tombstone) |
   | `0`–`5` | Star rating | `cull\|rating` = `0..=5` |
   | `6`–`9` / `Shift+9` (or custom color keys) | Color label | `cull\|label` = `"red"` (`6`) / `"yellow"` (`7`) / `"green"` (`8`) / `"blue"` (`9`) / `"purple"` (`Shift+9` or custom `ColorLabelMap`) |
   | `G` / `Space` / `Enter` | Contact Sheet (`G`) / Toggle Contact Sheet ↔ Shared `LoupeDetailView` | Switches `CullSurfaceMode::{ContactSheet, Loupe, Compare}` |
   | `Z` / Double-tap | Toggle `Fit` ↔ `1:1` (`100%`) punch-in | Sets `LoupeViewportState.zoom_mode` at cursor/AF-point |
   | `C` / `Alt+2`..`Alt+4` | Enter 2-up / N-up `CompareView` (with synchronized pan/zoom; `2..=4` selected or `Alt+2`..`Alt+4`) | Locks `CompareViewState` across pinned reference + active candidates |
   | `E` | Open active frame(s) in `Edit` (`UiMode::Edit`) | Hands off `AssetId` + `LoupeViewportState` seamlessly to `Edit` |
   | `I` / `H` / `J` / `F` | Toggle EXIF HUD / Histogram / Clipping / Face-AF overlays | Updates `LoupeOverlayFlags` identically in `I/O -> Cull` and `Edit` |

   - Because tag bindings live exclusively on `IoCullWorkspaceState` (inside `mudroom-ui-core`), users or custom Views can rebind hotkeys to arbitrary `TagKey`/`TagValue` pairs (e.g., flag-only, color-only, or client-select custom `ns|key`) with zero schema changes in `mudroom-catalog`.

### 7.2 Shared `LoupeDetailView` & `CompareView` Component Contract (`I/O -> Cull` + `Catalog` + `Edit`)

**Single-Component Rule:** `mudroom-ui`'s proposed `loupe` module (backed by pure state in `mudroom-ui-core`) provides **one** GPU `LoupeDetailView` and `CompareView` reused identically by **`I/O -> Cull`**, **`Catalog`**, and **`Edit`** (pairing with the single shared `ContactSheetGrid` in [`catalog-view.md`](catalog-view.md) §2). Separate or forked loupe widgets inside `I/O`, `Catalog`, or `Edit` are explicitly forbidden.

```rust
pub enum LoupeHostMode {
    /// I/O Culling host: surrounds the shared canvas with Photo-Mechanic cull bar,
    /// View-owned KV tag pills, location/cache badge, and rapid-advance keyboard routing.
    IoCull,
    /// Catalog host: surrounds the exact same shared canvas with Tag/Collection quick-apply
    /// chips, FaceRegion / Auto-Tag triage, and multi-replica inspector ([`catalog-view.md`]).
    Catalog,
    /// Edit host: surrounds the exact same shared canvas with the 5-card Stock Edit
    /// Inspector, Scopes, Speed-Edit hold-key+drag HUD, and Crop/Straighten handles.
    Edit,
}

pub enum ZoomMode {
    Fit,
    OneToOne,      // 100% (1 source pixel = 1 display pixel; triggers Tier 2/3 RAW escalation)
    TwoToOne,      // 200% (critical focus / hair / grain check)
    Custom(f32),   // Pinch-zoom / scroll-wheel factor
}

pub struct LoupeViewportState {
    pub zoom_mode: ZoomMode,
    /// Normalized image-space pan center `(0.0..=1.0, 0.0..=1.0)` so switching
    /// Fit <-> 1:1, stepping between burst frames, or locking Compare panes stays anchored.
    pub pan_norm: [f32; 2],
    pub overlays: LoupeOverlayFlags, // exif_hud, histogram, clipping_j, before_after, faces_f, crop_r
    /// Monotonic counter incremented on every frame switch to cancel stale background jobs.
    pub frame_epoch: u64,
}

pub struct ComparePane {
    pub target: CullTargetRef,       // AssetId or unhashed (LocationId, RelPath)
    pub pinned_reference: bool,      // Lock candidate on left/top while cycling right/N-up frames
    pub resolved_tier: PreviewTier,  // EmbeddedPreview | SmartProxy512 | SmartProxy2048 | FullOriginal
}

pub struct CompareViewState {
    pub panes: Vec<ComparePane>,     // 2-up default; up to N-up (2..=4 on Desktop, 2-up split on Mobile)
    pub sync_pan_zoom: bool,         // Default true: dragging/punching-in pans & zooms all panes together
    pub active_pane_idx: usize,
}
```

**Exact Host-Seam Contract:**
- **Shared inside `LoupeDetailView` / `CompareView`:**
  - `wgpu` texture presentation (native `libimg-wgpu` / `ImageStore` mip tiles; `RemoteHttpBackend` streamed tiles/proxies in PWA),
  - Normalized zoom/pan (`Fit` / `1:1` / `2:1` / pinch-zoom / cursor-anchored punch-in),
  - Synchronized 2-up / N-up `CompareView` (with pin-reference lock, swap `S`, and instant per-pane `P`/`X`/`0-5` badges),
  - Unified overlays: EXIF exposure/lens HUD (`I`), live RGB/Luma histogram (`H`), `J` clipping triangles, `Before|After` split/toggle (`\`), and `F` face/AF focus boxes (`RegionRect`).
- **Host-owned outside `LoupeDetailView`:**
  - `LoupeHostMode::IoCull` attaches the `I/O -> Cull` top bar (`Location` / `Watcher` / `Ingest Batch` scope, `Contact Sheet | Loupe | Compare` switch, `Send Picks to Ingest / Edit` CTA) and lightweight bottom filmstrip / tag strip.
  - `LoupeHostMode::Edit` attaches the left History/Variants column, right Scopes + 5-card Stock Edit Inspector (`edit.md` §7.3), `R` geometry/crop interaction handles, Speed-Edit HUD, and bottom 1-to-N Sync Filmstrip (carrying over the active `LoupeViewportState` seamlessly when pressing `E` from `I/O -> Cull`).

### 7.3 UI-Coordinated Lazy Resolution Escalation & Zero-Stutter Cancellation

To match Photo Mechanic's zero-stutter speed while giving Lightroom-grade `1:1` RAW sharpness inspection without storing fetch policies in `mudroom-catalog` or `mudroom-io`, **`mudroom-ui` orchestrates a 4-tier lazy resolution ladder**:

| Tier | Source & Decode Path | Target Latency | Trigger Policy (Coordinated by `mudroom-ui`) |
|---|---|---|---|
| **Tier 0** | `EmbeddedPreview` (`libimg_raw::extract_raw_preview` + `decode_jpeg_scaled` / SIMD JPEG) | **`< 1 ms`** (`0 ms` UI block) | **Immediate on every frame paint & rapid `→ → →` scrub.** Reads only the embedded JPEG byte range (via local FS or bounded `mudroom-io` range read) with zero RAW mosaic decode. |
| **Tier 1** | `SmartProxy512` / `SmartProxy2048` (`libimg-store` `ImageStore` / `TileSource`) | **`1–5 ms`** warm | Served immediately if already in `ReadThroughMediaCache`; generated/fetched lazily in the background when viewing color-managed `Edit` previews or when a camera lacks a large embedded JPEG. |
| **Tier 2** | `FullOriginal` seekable ROI (`libimg-raw` + `libimg-wgpu` tiled demosaic) | **`~15–40 ms`** ROI | Triggered **lazily** on pause (`dwell_escalate_ms`, default `120 ms`) when zoomed to `1:1`/`2:1` **or immediately** on explicit `1:1` punch-in (`Z` / double-tap) or entering `Edit`. |
| **Tier 3** | Full-frame `FullOriginal` + `EditDelta` / `StyleProfile` (`mudroom-edit` + `libimg-wgpu`) | Background / GPU | Triggered when `Edit` slider scrubbing or full-res `Before\|After` / scope inspection requires full linear RAW pixels; fetched from online `Location`s via `mudroom-io` read-through cache when absent locally. |

**Zero-Stutter Cancellation & Concurrency Invariants (Must-Handle Guarantees):**

1. **Epoch-Stamped Cancellation (`frame_epoch`):** Every frame advance (`→`/`←`/filmstrip click) increments `LoupeViewportState.frame_epoch` synchronously (`0 ms`). Any pending Tier 1/2/3 `mudroom-io` fetch or `libimg` RAW demosaic job carries `(target, requested_tier, frame_epoch)`. Workers check `job.frame_epoch == current_frame_epoch` before starting and at decode/tile boundaries; **stale jobs from skipped frames are dropped/aborted immediately**, ensuring a 20-keystroke `→ → →` burst never queues a decode or network backlog.
2. **Dwell Debounce Before Heavy RAW Escalation:** While holding `→` to flip rapidly through a burst, `mudroom-ui` stays strictly on **Tier 0** (`< 1 ms` embedded preview) and does **not** dispatch full-RAW demosaics or remote `FullOriginal` pulls until either the user pauses for `dwell_escalate_ms` (`120 ms`) or explicitly requests `1:1` / `2:1` punch-in.
3. **Priority Preemption (`SlabPriority::Priority` + `FgGuard`):** Active `LoupeDetailView` / `CompareView` ROI requests run at `libimg_io::SlabPriority::Priority` with an active `libimg_store::FgGuard` so interactive pan/zoom (`<= 8.3 ms` p95 frame budget, `60–120 Hz`) immediately preempts background `±K` neighbor prefetch (`IdleSyncPolicy`) and bulk ingest/proxy jobs.
4. **Offline Original Honesty (`CacheMissOffline`):** If the user punches in `1:1` on an asset whose `FullOriginal` is `Absent` in `ReadThroughMediaCache` and all `asset_replicas` holding `FullOriginal` are `Offline`, `LoupeDetailView` keeps displaying the best cached tier (`EmbeddedPreview` / `SmartProxy2048`) without error-flicker and renders a crisp status pill naming the exact offline `Location`(s) (`"1:1 RAW on Studio NVMe (Offline) — showing SmartProxy2048"`).

---

## 8. Cross-Platform UI Layout, CLI Parity & Security

### 8.1 `UiMode::Io` 5-Subtab Workspace Across `LayoutClass`

`UiMode::Io` (replacing `UiMode::Transport`) organizes its five sub-areas cleanly across [`ui-platforms.md`](ui-platforms.md)'s `LayoutClass` matrix:

| Sub-Tab | `Desktop` / `Tablet` Layout | `CompactMobile` / `CompactLandscape` Layout | Key Controls & Virtualized Lists |
|---|---|---|---|
| **`Locations`** | 2–3 pane split: Left `Locations` list (all known online/offline) + Center virtualized `LocationInventory` path/file tree + Right `File & Replicas Inspector` (`AssetLocationsView` + `CacheResidency`) | Segmented sub-bar (`Locations \| Watchers \| Ingest \| Cull \| Repos`) + drill-down stack (`Locations -> Files -> Replicas Inspector`) | `Add/Edit/Delete Location`, `Probe`, `Scan`, `Pin/Evict Cache`, `Fetch Original`, `Cull Location`, `Send to Ingest` |
| **`Watchers`** | Split list + detail/form editor (`WatcherSpec`, `IngestFilterMode`, `PathTransformConfig`, `QuiescenceGate`, live counters) | Single-column card list (`>= 44x44 pt` controls) + drawer editor | `New Watcher`, `Edit`, `Pause/Resume`, `Run Now`, `Cull Queued`, `Delete` |
| **`Ingest`** | Left `M -> N Route, Filter-Queue & PathTransform` composer + Right `Dry-Run PlanPreview` (`show_rows`, dedup status) & `TransferSnapshot` / `PoolTelemetry` | Stacked sub-steps (`Sources -> Filter -> Transforms -> Dests -> Plan -> Telemetry`) with `short_height` inline scroll | `1..M Sources`, `Queue Human Filter / Immediate`, `1..N Dests`, `Template`, `Dedup/Collision`, `Dry-Run`, `Copy/Move`, `Resume/Cancel` |
| **`Cull`** | Left/top **Queued Filter Requests** (`Manual` / `Watcher` / `Location`) + Full-height center **Contact Sheet (`show_rows`) / Shared `LoupeDetailView` / 2-up–N-up `CompareView`** + collapsible right EXIF/Tag/Cache drawer + bottom filmstrip | Top 55% pinned shared `LoupeDetailView` (or 2-up split `CompareView` / grid) + bottom `>= 44x44 pt` single-thumb `P/X/U/1-5/Color`, `1:1`, & `Apply Filter` bar | `Filter Queue`, `Contact Sheet \| Loupe \| Compare`, `Fit \| 1:1 \| 2:1`, `Sync Pan`, `P/X/U`, `0–5`, `Colors`, `Apply Filter -> Transform & Ingest`, `Send to Edit` |
| **`Repos & Sync`** | Top `Read-Through Cache` summary bar + `RepoRemote` table (`origin` + mirrors, ahead/behind, lag, health) + `Sync Activity Log` | Single-column repo cards with clear `Ahead/Behind/Offline` pills + `Sync All` CTA | `Add Repo`, `Sync All`, per-repo `Fetch / Push / Sync`, `Auto-Sync` toggle, `Cache Budget / Clear Unpinned` |

All panels obey `MudroomPalette` semantic tokens (`Online`/`Synced`, `Offline`, `Degraded`/`Ahead`/`Behind`, `AuthNeeded`/`ConflictReview`), middle-elide long URIs/paths (`.../<dir>/<file.CR3>`), wrap `blake3` hashes without horizontal overflow, and preserve `UiState` LKG across `RemoteHttpBackend` SSE reconnects.

### 8.2 CLI & `RemoteHttpBackend` (PWA) Parity

| Capability | CLI (`mud io` / `mud catalog`) | HTTP/SSE PWA Backend (`mud ui --web`) |
|---|---|---|
| **Locations CRUD & Index** | `mud io locations {list, add, show, update, remove, probe, scan, tree, where <asset>}` (`--json` / `--agent`) | `GET /api/library/locations`, `POST /api/library/locations/{register,probe,scan,rebind}`, `DELETE /api/library/locations/:id`, `GET /api/io/index` |
| **Multi-Repo Sync & Cache** | `mud catalog repo {list, add, update, remove, status}`, `mud catalog sync [--all \| --repo <name>]`, `mud io cache {status, prune, pin, evict}` | `GET /api/io/repo/status`, `POST /api/io/repo/{sync,remotes}`, `DELETE /api/io/repo/remotes/:name`, `POST /api/catalog/sync`, `GET /api/io/cache/status`, `POST /api/io/cache/prune` + SSE events on `/api/events` |
| **Watchers CRUD** | `mud io watchers {list, add, show, update, pause, resume, run-once, remove}` (keeping `mud io watch <src> <dests...>` one-shot mode unambiguous) | `GET/POST /api/io/watchers`, `POST /api/io/watchers/:id/{enable,disable,run-once}`, `DELETE /api/io/watchers/:id` |
| **Ingest Composer (`M -> N` + Dedup)** | `mud io {plan, copy, move, status}` (upgrading `1 -> N` to `--from <loc_or_uri>... --to <loc_or_uri>...` with `--dedup` & `--queue-filter`) | `POST /api/plan`, `POST /api/transfers` (`M -> N` `sources` + `destinations`), `POST /api/transfers/:id/cancel` + SSE on `/api/events` |
| **I/O Culling, Filter Queue & Lazy Preview** | `mud io preview-remote <url>` / `mud catalog tag` + `--agent` cull telemetry manifest (`libimg.probe@v1`) | `GET /api/media/{thumb,preview,full,detail}/:id` (with `frame_epoch` cancellation), `GET /api/io/cull/sessions`, `POST /api/io/cull/{decide,commit}` |

All HTTP endpoints enforce bearer auth (`HttpOnly; SameSite=Strict; Path=/api` cookie or `Authorization` header), `Redactor` credential scrubbing (`redact_uri_credentials` / `scrub_uri_userinfo_password`), traversal jailing (`RelPath`), and fail-closed offline behavior for destructive actions in PWA mode.

---

## 9. Phased Rollout & Non-Goals

### Rollout Phases

- **`[P0]` Core `IoViewState`, Location Registry, Offline File Index & `Repos & Sync` Backend:**
  - Add pure `IoViewState`, `LocationRecord`, `LocationInventory`, `AssetLocationsView`, `CacheResidency`, `RepoRemoteStatus`, `WatcherRecord`, and `IoCullWorkspaceState` / `LoupeViewportState` types to `mudroom-ui-core` (remaining `wasm32`-clean and zero-I/O).
  - Persist `locations` and `location_index` in local SQLite (`LocalBackend` / `mudroom-io`), unify `CatalogState` `LocationBinding` projection into `AssetLocationsView`, and expose `UiMode::Io` 5-subtab shell (`Locations`, `Watchers`, `Ingest`, `Cull`, `Repos & Sync`) with `ScrollArea::show_rows` virtualization.
- **`[P1]` Git-Model Multi-Repo Auto-Sync, Read-Through Media Cache, Persisted Watchers, `M -> N` Dedup & Shared `LoupeDetailView`:**
  - Extend `CatalogCheckoutManifest` for named `RepoRemote`s + per-remote `actor_watermarks`, add `mud catalog repo` / multi-repo `sync`, and wire the opportunistic reachability-driven auto-sync coordinator (including `.lrcat` / external adapter import propagation).
  - Implement bounded LRU `ReadThroughMediaCache` + offline `WalUploadQueue` spooling, persisted `WatcherSpec` CRUD (`OnMount` + `Continuous`), `M -> N` deduplicated `MultiSourceTransferRequest`, queued `Human` filter handoff (`Queue -> Human Filter -> Path Transforms -> M -> N Commit`), and full `/api/io/*` + `/api/catalog/repos` PWA parity.
  - Land the single shared `LoupeDetailView` / `CompareView` (`mudroom-ui` + `mudroom-ui-core` `loupe` module), `< 1 ms` `extract_raw_preview` + `decode_jpeg_scaled` contact sheet, `frame_epoch`-canceled lazy resolution escalation, and View-owned KV culling hotkeys in `I/O -> Cull` (reused identically by `Edit`).
- **`[P2]` Volume UUID Auto-Discovery, Native File/Keychain Bridges & Multi-Machine Polish:**
  - Wire OS removable-drive UUID detection (`OnMount` auto-trigger on macOS/Linux/mobile), OS Keychain/Keystore secret resolution, and `feature-map.toml` + `ui_geometry_invariants` + CDP gate coverage across all 5 `I/O` subtabs (including `LoupeDetailView` / `CompareView` layout invariants).

### Non-Goals

- **No agentic culling provider or arbitrary image transform hooks in this phase:** Both **Agentic Culling filter providers** (automated agent proposals on queued filter requests) and **arbitrary image transforms / pipeline hooks** (`libimg` / `mudroom-edit` / filter DAG hooks on Ingest routes and Watchers) are deferred to [`../todo.md`](../todo.md).
- **No duplicate loupe implementations:** `I/O -> Cull` and `Edit` MUST share `LoupeDetailView` / `CompareView`; neither view may fork its own zoom/pan/overlay/decode pipeline.
- **No view/workflow concepts inside `mudroom-io`, `mudroom-catalog`, or `mudroom-edit`:** Core engines stay strictly workflow-agnostic (the engine-vs-view layering invariant in [`architecture.md`](architecture.md) §1.1); all view orchestration, hotkey/KV tag bindings, filter queues, and lazy resolution policies live in `mudroom-ui` / `mudroom-ui-core` and CLI orchestrators.
- **No Rust code modifications in this specification:** All implementation slices land in follow-on `[P0]`–`[P2]` tasks after review of this spec.
