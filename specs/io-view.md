---
title: Mudroom I/O View, Locations, Offline Index, Multi-Repo Sync, & Watchers
status: review
summary: I/O View state, Locations CRUD, offline path/file index, Git-model multi-repo CRDT sync and read-through cache, Watcher CRUD, and Ingest Composer.
updated: 2026-12-30
---

# Mudroom `I/O` View, Locations, Offline Index, Multi-Repo Sync, & Watchers

- **Status:** `review` — Architecture, domain state model (`IoViewState`), Locations CRUD, offline path/file index, Git-model multi-repo CRDT sync, read-through media cache, Watcher CRUD, Ingest Composer, and cross-platform UI/CLI parity specification ready for owner review.
- **Companion specs:** [`architecture.md`](architecture.md) (§1.1 workflow-agnostic engines vs. bundled views, §2 Step 1 single-read `1 -> N` ingest), [`ui-platforms.md`](ui-platforms.md) (`UiMode::Io`, `LayoutClass`, `RegionState`, `ScrollArea::show_rows` virtualization, credential isolation), [`adapters.md`](adapters.md) (bidirectional 6-ecosystem catalog import/sync), [`edit.md`](edit.md) (downstream edit workflows), [`../todo.md`](../todo.md) (deferred arbitrary image pipeline hooks on ingest/watchers).
- **Grounded codebase surfaces:**
  - `crates/mudroom-core/src/domain.rs` (`AssetId`, `EndpointScheme`, `EndpointUri`, `RelPath`, `CollisionPolicy`, `TransferMode`, `EntryMeta`, `EntryFingerprint`, `WatchEvent`)
  - `crates/mudroom-core/src/transform.rs` (`PathTransformConfig`, `PathTransform`, `TransformStep`, `RouteRule`)
  - `crates/mudroom-core/src/schema.rs` (`MudroomConfig`, `TransportConfig`, `CloudConfig`, `NasConfig`, `ResourcePreset`)
  - `crates/mudroom-io/src/endpoint.rs` (`SourceEndpoint`, `DestEndpoint`, `StagedSink`, `ListingResult`)
  - `crates/mudroom-io/src/watcher.rs` (`Watcher`, `WatcherHandle`, `WatchConfig`, `QuiescenceGate`)
  - `crates/mudroom-io/src/journal.rs` (`SeenStore`) & `crates/mudroom-io/src/engine.rs` (`TransportEngine`, `TransferRequest`, `BatchTransferRequest`)
  - `crates/mudroom-catalog/src/model.rs` (`LocationKey`, `LocationBinding`, `ActorId`), `crates/mudroom-catalog/src/crdt.rs` (`HlcTimestamp`, `HlcClock`, `CatalogOp`, `CatalogEvent`, `CatalogState`), `crates/mudroom-catalog/src/store.rs` (`CatalogCheckout`, `SqliteCatalogStore`), `crates/mudroom-catalog/src/postgres_store.rs` (`PostgresCatalogStore`, `TransportCatalogStore`, `sync`, `sync_with_events`)
  - `crates/mudroom-ui-core/src/state.rs` (`UiState`, `RouteBuilderState`), `crates/mudroom-ui-core/src/plan.rs` (`PlanPreview`), `crates/mudroom-ui-core/src/backend.rs` (`TransportUiBackend`, `TransferSnapshot`, `PoolTelemetry`), `crates/mudroom-ui-core/src/layout.rs` (`UiMode`)
  - `crates/mudroom-cli/src/io.rs` (`mud io`) & `crates/mudroom-cli/src/catalog.rs` (`mud catalog`)

---

## 1. Purpose, Core Invariants & Grounded Baseline

Photographers work across **multiple machines** (field laptop, studio workstation, tablet/phone PWA) and **intermittent storage** (SD/CFexpress cards, USB SSDs, home NAS, cloud buckets, Postgres hubs). The **`I/O` View** (`UiMode::Io`, superseding the legacy `Transport` label) is Mudroom's unified workspace for managing where files live, where library state is stored and synced, what automated watchers are active, and how bytes flow from sources to destinations.

Four foundational invariants govern this design:

1. **Strict Layering (`mudroom-ui` coordinates; engines stay workflow-agnostic):**
   - `mudroom-io`, `mudroom-catalog`, and `mudroom-edit` remain strictly **UI-, view-, and workflow-agnostic** primitives: moving/probing bytes (`mudroom-io`), storing identity/CRDT state + `LocationBinding`s + raw typed KV tags (`mudroom-catalog`), and executing non-destructive image edits (`mudroom-edit`).
   - **`mudroom-ui` (`mud ui`)** is the bundled default set of Views and owns workflow coordination across engines — deciding when to serve from local read-through cache vs. pulling bytes from online `Location`s, when to trigger opportunistic multi-repo CRDT sync, and which raw KV provenance tags (`ingest|batch`, `ingest|source`, `ingest|at`) to stamp during ingest.
2. **Offline-First Visibility Across All Three Axes of `IoViewState`:**
   Even when drives are ejected, NAS shares are unreachable, or cloud tokens expire, the `I/O` View always maintains and renders:
   - **All known `Location`s** (with last-known reachability and diagnostic reason),
   - **All known paths and files per `Location`** (browsable tree with size, mtime, `blake3` when known, and sync state — even with zero underlying bytes cached locally), and
   - **All known `Location`s for each file** (every physical replica, mirror, or read-through cache entry for a file, its per-location reachability, and local cache residency tier).
3. **Read-Through Media Cache + Centralized / Mirrored Library State (Git Model):**
   - Media bytes follow a **local read-through cache + centralized/mirrored canonical store** pattern: UI/Edit/Cull workflows read from fast local cache (`EmbeddedPreview`, `SmartProxy`, or cached `FullOriginal`), transparently fetching missing bytes on demand from the highest-priority `Online` `Location` holding that file, and queueing/spooling writes durably when centralized destinations are offline.
   - Library metadata (`CatalogState`, including `.xmp` edits, ratings/flags, tags, `LocationBinding`s, and external imports such as Lightroom `.lrcat` updates) uses a **Git-model multi-repo CRDT sync**: every machine operates on a local `CatalogCheckout` and syncs (`fetch` + commutative HLC/CRDT merge + `push`) across **1 or more named Library Repositories** (`PostgresCatalogStore` hubs, `TransportCatalogStore` cloud/NAS bundles, and mirrors) whenever reachable.
4. **Zero-Secret Persistence & Deferred Image Pipelines:**
   - Credentials never touch disk in `.mudroom.toml`, location registries, repo manifests, SQLite caches, or UI state (`redact_uri_credentials` / env-var bindings / OS Keychain only).
   - Attaching arbitrary image processing pipelines (`libimg` / `mudroom-edit` / external filter DAG hooks) to ingest routes and watchers is **explicitly deferred** to [`../todo.md`](../todo.md); no stub pipeline code or dead config fields are added in this phase.

### 1.1 Grounded Reality: Implemented Today vs. Proposed Here

| Capability | Current Status | Grounded Reality & Gap Closed by This Spec |
| :--- | :--- | :--- |
| Endpoint schemes (`file`, `http(s)`, `smb`, `sftp`, `s3`, `gs`, `az`, `gdrive`, `dropbox`, `box`, `onedrive`) & `SourceEndpoint::probe()` | **Implemented** in `mudroom-core` & `mudroom-io` | R2 and S3-compatible stores run over `s3://` with `CloudConfig.s3.endpoint`; NFS runs via OS mount `file://` (optional native `nfs://` adapter planned). Gap: no persisted named `Location` registry or offline inventory index in `IoViewState`. |
| Streaming `1 -> N` copy/move, `PathTransform`, `SeenStore` WAL, & `QuiescenceGate` watcher | **Implemented** in `mudroom-io` & `mudroom-cli` | `mud io {plan, copy, move, watch, status}` and `RouteBuilderState` / `PlanPreview` already exist. Gap: watchers are ephemeral CLI processes (`mud io watch`), not persisted CRUD rules bound to named `Location`s. |
| HLC/CRDT `CatalogCheckout`, `SqliteCatalogStore`, `PostgresCatalogStore`, `TransportCatalogStore`, & `sync_with_events` | **Implemented** in `mudroom-catalog` | Bidirectional CRDT sync works for one `--hub` at a time via CLI/UI button. Gap: no multi-repo remote registry (`origin` + `mirrors`), ahead/behind status, opportunistic auto-sync loop, or UI `Repos & Sync` panel. |
| `LocationKey` & `LocationBinding` per `AssetId` | **Implemented** in `mudroom-catalog` | `CatalogState` tracks per-asset `LocationBinding`s (`(asset_id, endpoint_uri, rel_path, present, byte_len, mtime_ns, sidecar_path, sidecar_blake3)`). Gap: needs pre-hash uningested path indexing (`IndexedFileRecord`) and unified per-file replica + cache-residency projection in `IoViewState`. |
| `I/O` View (`UiMode::Io`), `Locations`, `Watchers`, `Ingest`, `Repos & Sync`, & read-through media cache | **Proposed** (`[P0]`–`[P2]`) | Replaces legacy `UiMode::Transport` with a 4-subtab `I/O` workspace wired identically across native desktop, mobile, and `wasm32` PWA (`RemoteHttpBackend`). |

---

## 2. Core `I/O` View State Model (`IoViewState`)

To guarantee that the UI, CLI, and `wasm32` PWA render the exact same view of Locations, files, replicas, cache residency, watchers, and library repos without UI-thread I/O, `mudroom-ui-core` maintains a pure, serializable `IoViewState` snapshot populated asynchronously by `LocalBackend` or `RemoteHttpBackend` (`/api/io/*`):

```text
IoViewState
├── locations: BTreeMap<LocationId, LocationRecord>          // 1) All known Locations (online or offline)
├── location_files: BTreeMap<LocationId, LocationInventory>  // 2) All known paths/files per Location (even w/o bytes)
├── asset_replicas: BTreeMap<AssetId, AssetLocationsView>    // 3) All known Locations & cache residency per file
├── repos: BTreeMap<RepoName, RepoRemoteStatus>              // Git-model library remotes (origin + mirrors)
├── media_cache: ReadThroughCacheStatus                      // Local cache usage, pins, pending write-back queue
├── watchers: BTreeMap<WatcherId, WatcherRecord>             // Persisted Watcher CRUD specs + live runtime state
└── ingest: IngestComposerState                              // RouteBuilderState + PlanPreview + TransferSnapshot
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

Mudroom separates **Library Metadata State** (small, structured, CRDT-merged, synced everywhere) from **Media Byte Payloads** (large RAWs/proxies, cached read-through locally and stored in centralized/mirrored media Locations).

### 4.1 Multi-Repo Library Topology (Git Model)

```text
  Machine A (Field Laptop)                     Machine B (Studio Workstation)
  ┌───────────────────────────┐                ┌───────────────────────────┐
  │ Local CatalogCheckout     │                │ Local CatalogCheckout     │
  │  • events/<actorA>.ndjson │                │  • events/<actorB>.ndjson │
  │  • snapshot.mudroom.cat   │                │  • snapshot.mudroom.cat   │
  │  • cache.sqlite (FTS5)    │                │  • cache.sqlite (FTS5)    │
  │  • repos[] remotes        │                │  • repos[] remotes        │
  └──────┬─────────────┬──────┘                └──────┬─────────────┬──────┘
         │             │                              │             │
         │ auto-sync   │ auto-sync (on reachability)  │ auto-sync   │
         ▼             ▼                              ▼             ▼
  ┌──────────────┐    ┌────────────────────────┐     ┌───────────────────┐
  │ origin (Hub) │    │ mirror-nas (Bundle)    │◄───►│ mirror-s3 (Cloud) │
  │ PostgresStore│    │ TransportCatalogStore  │sync │ TransportCatalog  │
  │ (Central DB) │    │ smb://nas/mudroom-lib  │     │ s3://lib-mirror   │
  └──────────────┘    └────────────────────────┘     └───────────────────┘
```

Each machine maintains a `CatalogCheckout` (`.mudroom/catalog/`) configured with **1 or more named `RepoRemote`s** (the Git remote model):

```rust
pub struct RepoRemote {
    pub name: String,                  // e.g. "origin", "nas-mirror", "cloud-mirror"
    pub catalog_id: String,            // Must match CatalogCheckoutManifest.catalog_id
    pub kind: RepoBackendKind,         // PostgresHub | TransportBundle
    pub redacted_uri: String,          // Credentials scrubbed; password/token via env or Keychain
    pub auth_env: Option<String>,      // e.g. "MUDROOM_PG_PASSWORD"
    pub role: RepoRole,                // PrimaryHub | ReadWriteMirror | ReadOnlyMirror
    pub auto_sync: bool,               // Opportunistic fetch+merge+push when reachable
    pub priority: u16,                 // Sync preference order when multiple remotes are online
}
```

- **`PrimaryHub` (`PostgresCatalogStore` or primary `TransportCatalogStore`):** Centralized team/multi-machine hub.
- **`ReadWriteMirror` (`TransportCatalogStore` on `smb://`, `sftp://`, `s3://`, `gs://`, `file://` USB shuttle):** Full `.mudroom/catalog/` CRDT mirror (`events/<actor>.ndjson` + `snapshot.mudroom.cat.json`) that can accept pushes when the primary hub is down or unreachable, and later reconcile back into `origin`.
- **`ReadOnlyMirror`:** Pull-only replica for field/mobile devices or backup verification.
- **Per-Remote Watermarks:** `CatalogCheckoutManifest` extends `last_synced_watermarks` to `remote_watermarks: BTreeMap<RepoName, BTreeMap<ActorId, HlcTimestamp>>` (preserving backward compatibility with single-hub manifests). Each remote independently tracks **Ahead** (local events newer than that remote's watermark), **Behind** (remote events newer than local `actor_watermarks`), **Last Synced At**, and **Sync Health** (`Synced | Ahead | Behind | Diverged | Offline | AuthNeeded | Error`).

### 4.2 Git-Model Sync Protocol & CRDT Convergence (Zero Split-Brain)

Syncing with any reachable `RepoRemote` executes a deterministic, idempotent 4-step pipeline over `sync_with_events` (with a lightweight watermark-only `actor_watermarks` probe planned in `[P1]` so `Behind` badge polling avoids full `load_state()` reads):

1. **`fetch`:** Query the remote's `actor_watermarks` and pull only remote `CatalogEvent`s newer than local `actor_watermarks`.
2. **Commutative CRDT `merge`:** Apply pulled events into local `CatalogState`. Because every `CatalogOp` is governed by `HlcTimestamp(wall_ms, logical, actor_id)` (LWW per field/tag/variant/location register, per-item LWW register with `None` tombstone for `CollectionCrdt`, and monotonic actor shards `events/<actor>.ndjson`), merges are **associative, commutative, and idempotent**:
   - Syncing `Machine A <-> mirror-nas`, then `mirror-nas <-> origin`, then `Machine B <-> origin` produces the **bit-for-bit identical materialized `CatalogState`** regardless of sync order or temporary partitions.
   - **External catalog updates (e.g., Lightroom `.lrcat`):** When a user runs an import/update from `.lrcat` (or Capture One / darktable / digiKam / Photo Mechanic / Apple Photos via `specs/adapters.md`) on Machine A, the adapter emits deterministic HLC `CatalogEvent`s **only for newly added or changed fields** (skipping untouched fields so re-importing an unchanged `.lrcat` never bumps HLC timestamps or clobbers Machine B's concurrent edits on the same field). Those events replicate cleanly through `origin` and mirrors to Machine B without overwriting concurrent edits on unrelated photos or fields on Machine B.
   - **`.xmp` file conflict handling:** If an `.xmp` sidecar on disk was mutated externally while offline (detected via `LocationBinding.sidecar_blake3`), the 3-way sidecar check surfaces `RegionState::ConflictReview` rather than silently clobbering either copy.
3. **`push` (unless `ReadOnlyMirror`):** Push local events newer than the remote's `actor_watermarks` via `remote.append_events(&to_push)` (atomic SQL transaction on Postgres; atomic per-actor `events/<actor>.ndjson` staged commit + snapshot update on `TransportCatalogStore`).
4. **Commit Watermarks & Rebuild Query Cache:** Advance `remote_watermarks[remote.name]` **only after confirmed remote commit**, then refresh `cache.sqlite` (`SqliteCatalogStore`) asynchronously. If a network drop occurs mid-push, `events/<actor>.ndjson` retains all unconfirmed events and the next retry is 100% idempotent (duplicate `(actor_id, wall_ms, logical)` with identical payload is a no-op; mismatched payload returns `CatalogError::Conflict`).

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
  - When centralized destination Locations are `Offline` (e.g., field shoot on a laptop with only local NVMe online), the Ingest route commits locally, marks the centralized Location as `PendingUpload` in the durable `WalUploadQueue`, and **transparently drains pending uploads** via `mudroom-io` when the centralized Location returns `Online` (verifying `blake3` and flipping `LocationBinding.present = true` in the CRDT log).

---

## 5. Watchers CRUD & Configuration

### 5.1 Watcher Specification (`WatcherSpec`)

Watchers automate ingest from a bound Source `Location` to `1+` Destination `Location`s, evolving `mudroom-io::Watcher` (`WatchConfig`, `QuiescenceGate`, `SeenStore`) from a one-off CLI process into persisted, UI-manageable rules:

```rust
pub enum WatcherTriggerMode {
    /// Scan & ingest once whenever the bound Source Location transitions Offline -> Online
    /// (ideal for SD/CFexpress card readers and removable USB SSDs).
    OnMount,
    /// Continuous filesystem `notify` (local `file://`) or bounded polling (NAS/cloud)
    /// while the Source Location is Online.
    Continuous,
}

pub enum WatcherRunState {
    Active,
    Paused,
    WaitingForLocation, // Bound Source Location is currently Offline
    Draining,           // Transfer batch in flight
    Error { message: String },
}

pub struct WatcherSpec {
    pub id: WatcherId,
    pub name: String,
    pub enabled: bool,
    pub source_location_id: LocationId,
    pub source_subpath: Option<RelPath>,
    pub trigger_mode: WatcherTriggerMode,
    pub quiescence_ms: u64,            // Default: 500 ms (QuiescenceGate)
    pub poll_interval_ms: u64,         // Default: 2000 ms (for remote/fallback polling)
    pub emit_initial: bool,            // True: ingest unseen existing files; False: new arrivals only
    pub mode: TransferMode,            // Copy | Move (Move deletes source only after ALL dests commit)
    pub dest_location_ids: Vec<LocationId>, // 1+ destination Locations
    pub path_transform: PathTransformConfig, // template, transforms, routes, ignore globs, CollisionPolicy
    pub stamp_ingest_tags: bool,       // Stamps raw KV tags: ingest|batch, ingest|source, ingest|at
    pub resource_preset: ResourcePreset, // Quiet | Balanced | Ludicrous
}
```

### 5.2 Watchers CRUD & Runtime Behavior

- **Create / Edit / Duplicate / Delete:** Full CRUD in `I/O -> Watchers` (and `mud io watchers {list, add, show, update, pause, resume, run-once, remove}`, keeping legacy `mud io watch <src> <dests...>` unambiguous in `clap`). Editing an active watcher cleanly restarts its `WatcherHandle` with the updated `WatchConfig` and `PathTransformConfig` while preserving `SeenStore` history so already-ingested `(uri, key, size, mtime, etag)` entries are not duplicated.
- **Mount-Aware Lifecycle:**
  - `OnMount` watchers fire once per `Offline -> Online` transition (latched per mount epoch until unmount/remount so an idle card never re-triggers in a loop), transitioning `WaitingForLocation -> Draining -> WaitingForLocation` while honoring `quiescence_ms` and `ignore` globs (`*.THM`, `.DS_Store`, `*.tmp`).
  - `Continuous` watchers use OS `RecommendedWatcher` (`notify`) on `file://` Locations and `SourceEndpoint::list` polling on NAS/cloud Locations, gated by `QuiescenceGate` so partially written tethered/FTP files are never ingested mid-write.
- **Workflow-Agnostic Tag Stamping ([`architecture.md`](architecture.md) §1.1):** When `stamp_ingest_tags` is enabled, the `mudroom-ui` / CLI watcher coordinator calls `mudroom-catalog` to record raw, view-agnostic KV provenance tags (`ingest|batch`, `ingest|source`, `ingest|at`, `ingest|watcher_id`) — never hardcoded UI buckets (`Inbox`, `Previous Import`).
- **Controls & Observability:** Per-watcher row displays `WatcherRunState`, bound `Source -> Dests` badges, `quiescence_ms`, `Copy`/`Move` pill, live queue depth, `processed / skipped / failed` counters, `last_triggered_at`, and `Pause` / `Resume` / `Run Scan Now` / `Edit` / `Delete` actions (with explicit confirmation when `mode == Move` or deleting a watcher). When `mode == Move` and any destination Location is `Offline` (spooled via `WalUploadQueue`), source deletion **MUST NOT** execute until every destination commits and verifies `blake3` (and UI disables `Move` unless all destinations are online or explicitly warns that source deletion awaits spool drain).

---

## 6. Ingest Composer (`1 -> N` Transfer & Dry-Run Plan)

The **Ingest Composer** (`I/O -> Ingest`) upgrades `RouteBuilderState` (`crates/mudroom-ui-core/src/state.rs`) to work seamlessly with **both** registered `Location`s and ad-hoc `EndpointUri`s:

1. **Source Selection:**
   - Pick any registered `Location` (or paste an `EndpointUri` / pick a directory via `PlatformFileBridge`), optional subpath, and optional subset of files pre-selected from the `Locations` file tree.
   - If the Source `Location` is `Offline`, the composer shows `RegionState::OfflineStale` and allows drafting/saving the route or converting it into a Watcher, while disabling `Start Transfer` with a clear reason until `Online`.
2. **Destinations (`1 -> N` Multi-Sink Tee):**
   - Add/reorder `1+` Destination `Location`s (e.g., `Studio NVMe` + `Home NAS` + `Archive S3`), choose `Copy` vs. `Move` (confirming `Move` deletes source only after *all* destinations commit and verify `blake3`), and optionally enable offline spooling (`WalUploadQueue`) if a secondary destination is currently `Offline` (**safety invariant:** when `mode == Move`, source removal never runs while any destination remains spooled in `WalUploadQueue`, or `Move` is disallowed until all destinations are online).
3. **Deterministic Path Transformations (`0 ms` Live Preview):**
   - Configure `PathTransformConfig`: `template` (e.g., `{yyyy}/{mm}/{dd}/{camera}/{stem}.{ext_lower}`), ordered `TransformStep`s (`Lower`, `Upper`, `Slugify`, `StripPrefix`, `RegexReplace`), per-extension `RouteRule`s, `ignore` globs, and `CollisionPolicy` (`SkipIfSameHash`, `AutoSuffix`, `Overwrite`, `Fail`).
   - Every keystroke recomputes `PlanPreview` at `0 ms` in `mudroom-ui-core` (for both sample entries and live scanned source entries).
4. **Dry-Run Plan Review & Durable WAL Execution:**
   - Clicking `Dry-Run Plan` runs `TransportEngine::plan` against the live Source & Destination endpoints without writing bytes, rendering a virtualized `ScrollArea::show_rows` table of `(source_rel -> resolved_dest_rel, action, byte_len)` plus conflict/ignore summaries.
   - Clicking `Start Ingest` executes single-read `MultiSink` tee transfer backed by SQLite WAL (`SeenStore` + per-dest commit journal), reporting live `TransferSnapshot` & `PoolTelemetry` (`SlabPool` buffer availability, `reflink`/copy-path counters, `RateLimiter` throughput/IOPS; optional `[P1]` stage breakdown for source-read, hash/parse, dest-write, and catalog-commit) at `PROGRESS_COALESCE_INTERVAL_MS` (`33 ms`), with crash-safe `Resume` and `Cancel`.
5. **Deferred Arbitrary Image Pipelines (`../todo.md`):**
   - Post-ingest / inline image pipeline attachment (`libimg` / `mudroom-edit` / filter DAG hooks on Ingest routes and Watchers) is intentionally omitted here and tracked in [`../todo.md`](../todo.md).

---

## 7. Cross-Platform UI Layout, CLI Parity & Security

### 7.1 `UiMode::Io` 4-Subtab Workspace Across `LayoutClass`

`UiMode::Io` (replacing `UiMode::Transport`) organizes its four sub-areas cleanly across [`ui-platforms.md`](ui-platforms.md)'s `LayoutClass` matrix:

| Sub-Tab | `Desktop` / `Tablet` Layout | `CompactMobile` / `CompactLandscape` Layout | Key Controls & Virtualized Lists |
|---|---|---|---|
| **`Locations`** | 2–3 pane split: Left `Locations` list (all known online/offline) + Center virtualized `LocationInventory` path/file tree + Right `File & Replicas Inspector` (`AssetLocationsView` + `CacheResidency`) | Segmented sub-bar (`Locations \| Watchers \| Ingest \| Repos`) + drill-down stack (`Locations -> Files -> Replicas Inspector`) | `Add/Edit/Delete Location`, `Probe`, `Scan`, `Pin/Evict Cache`, `Fetch Original`, `Send to Ingest` |
| **`Watchers`** | Split list + detail/form editor (`WatcherSpec`, `PathTransformConfig`, `QuiescenceGate`, live counters) | Single-column card list (`>= 44x44 pt` controls) + drawer editor | `New Watcher`, `Edit`, `Pause/Resume`, `Run Now`, `Delete` |
| **`Ingest`** | Left `Route & PathTransform` composer + Right `Dry-Run PlanPreview` (`show_rows`) & `TransferSnapshot` / `PoolTelemetry` | Stacked sub-steps (`Route -> Plan -> Telemetry`) with `short_height` inline scroll | `Source`, `1+ Dests`, `Template`, `Collision`, `Dry-Run`, `Copy/Move`, `Resume/Cancel` |
| **`Repos & Sync`** | Top `Read-Through Cache` summary bar + `RepoRemote` table (`origin` + mirrors, ahead/behind, lag, health) + `Sync Activity Log` | Single-column repo cards with clear `Ahead/Behind/Offline` pills + `Sync All` CTA | `Add Repo`, `Sync All`, per-repo `Fetch / Push / Sync`, `Auto-Sync` toggle, `Cache Budget / Clear Unpinned` |

All panels obey `MudroomPalette` semantic tokens (`Online`/`Synced`, `Offline`, `Degraded`/`Ahead`/`Behind`, `AuthNeeded`/`ConflictReview`), middle-elide long URIs/paths (`.../<dir>/<file.CR3>`), wrap `blake3` hashes without horizontal overflow, and preserve `UiState` LKG across `RemoteHttpBackend` SSE reconnects.

### 7.2 CLI & `RemoteHttpBackend` (PWA) Parity

| Capability | CLI (`mud io` / `mud catalog`) | HTTP/SSE PWA Backend (`mud ui --web`) |
|---|---|---|
| **Locations CRUD & Index** | `mud io locations {list, add, show, update, remove, probe, scan, tree, where <asset>}` (`--json` / `--agent`) | `GET/POST/PATCH/DELETE /api/io/locations`, `POST /api/io/locations/{id}/{probe,scan}`, `GET /api/io/locations/{id}/files`, `GET /api/io/assets/{id}/locations` |
| **Multi-Repo Sync & Cache** | `mud catalog repo {list, add, update, remove, status}`, `mud catalog sync [--all \| --repo <name>] [--fetch-only \| --push-only]`, `mud io cache {status, prefetch, pin, evict}` | `GET/POST /api/catalog/repos`, `PATCH/DELETE /api/catalog/repos/{name}`, `POST /api/catalog/sync`, `GET /api/io/cache`, `POST /api/io/cache/{prefetch,pin,evict}` + SSE progress events on `/api/events` |
| **Watchers CRUD** | `mud io watchers {list, add, show, update, pause, resume, run-once, remove}` (keeping `mud io watch <src> <dests...>` one-shot mode unambiguous) | `GET/POST/PATCH/DELETE /api/io/watchers`, `POST /api/io/watchers/{id}/{pause,resume,scan}` |
| **Ingest Composer** | `mud io {plan, copy, move, status}` (accepting `--location <name>` or URI) | `POST /api/io/plan`, `POST /api/io/transfer`, `POST /api/io/transfer/cancel` + `BackendEvent` SSE on `/api/events` |

All HTTP endpoints enforce bearer auth (`HttpOnly; SameSite=Strict; Path=/api` cookie or `Authorization` header), `Redactor` credential scrubbing (`redact_uri_credentials` / `scrub_uri_userinfo_password`), traversal jailing (`RelPath`), and fail-closed offline behavior for destructive actions in PWA mode.

---

## 8. Phased Rollout & Non-Goals

### Rollout Phases

- **`[P0]` Core `IoViewState`, Location Registry, Offline File Index & `Repos & Sync` Backend:**
  - Add pure `IoViewState`, `LocationRecord`, `LocationInventory`, `AssetLocationsView`, `CacheResidency`, `RepoRemoteStatus`, and `WatcherRecord` types to `mudroom-ui-core` (remaining `wasm32`-clean and zero-I/O).
  - Persist `locations` and `location_index` in local SQLite (`LocalBackend` / `mudroom-io`), unify `CatalogState` `LocationBinding` projection into `AssetLocationsView`, and expose `UiMode::Io` 4-subtab shell (`Locations`, `Watchers`, `Ingest`, `Repos & Sync`) with `ScrollArea::show_rows` virtualization.
- **`[P1]` Git-Model Multi-Repo Auto-Sync, Read-Through Media Cache & Persisted Watchers:**
  - Extend `CatalogCheckoutManifest` for named `RepoRemote`s + per-remote `actor_watermarks`, add `mud catalog repo` / multi-repo `sync`, and wire the opportunistic reachability-driven auto-sync coordinator (including `.lrcat` / external adapter import propagation).
  - Implement bounded LRU `ReadThroughMediaCache` + offline `WalUploadQueue` spooling, persisted `WatcherSpec` CRUD (`OnMount` + `Continuous`), and full `/api/io/*` + `/api/catalog/repos` PWA parity.
- **`[P2]` Volume UUID Auto-Discovery, Native File/Keychain Bridges & Multi-Machine Polish:**
  - Wire OS removable-drive UUID detection (`OnMount` auto-trigger on macOS/Linux/mobile), OS Keychain/Keystore secret resolution, and `feature-map.toml` + `ui_geometry_invariants` + CDP gate coverage across all 4 `I/O` subtabs.

### Non-Goals

- **No arbitrary image pipeline hooks in this phase:** Attaching `libimg` / `mudroom-edit` / external filter DAG pipelines to Ingest routes and Watchers is deferred to [`../todo.md`](../todo.md).
- **No view/workflow concepts inside `mudroom-io` or `mudroom-catalog`:** Core engines stay strictly workflow-agnostic (the engine-vs-view layering invariant in [`architecture.md`](architecture.md) §1.1); all view orchestration lives in `mudroom-ui` / `mudroom-ui-core` and CLI orchestrators.
- **No Rust code modifications in this specification:** All implementation slices land in follow-on `[P0]`–`[P2]` tasks after review of this spec.
