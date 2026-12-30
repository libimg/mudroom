# Mudroom Deferred Work & Future Backlog (`todo.md`)

This file tracks intentionally deferred capabilities scoped out of current implementation slices so active specs and crates stay focused, honest, and free of dead stubs.

## 1. Attach Arbitrary Image Pipelines / Image Transforms to Ingest & Watchers

- **Requested context:** Manual ingest routes and automated watchers should eventually be able to attach arbitrary image transforms / processing pipelines (e.g., `libimg` `libimg.dag@v1` graphs, fitted `StyleProfile` recipes, `mudroom-edit` presets, or external filter DAG hooks) **after** the queued cull filter and path transformations (`Queue -> Filter -> Path Transformations -> Image Transforms -> M -> N Commit`).
- **Related spec:** [`specs/io-view.md`](specs/io-view.md) (§5 Watchers CRUD, §6 Many-to-Many `M -> N` Ingest Composer) and [`specs/architecture.md`](specs/architecture.md) (§1.1 Engine vs. View Boundary, §4 `libimg` primitives).
- **Why deferred:** Keep `I/O` View Foundations (Locations CRUD, offline file/path index, Git-model multi-repo sync, read-through cache, Watcher CRUD, human filter queue, Photo-Mechanic-speed `I/O -> Cull`, and `M -> N` deduplicated ingest) clean, verifiable, and free of speculative stub hooks.

### Intended Architectural Seam (For Future Implementation)

1. **Preserve the `mudroom-io` / `mudroom-edit` / `mudroom-ui` boundary:**
   - `mudroom-io` MUST remain pure byte transport (`M -> N` fan-in/fan-out, `blake3` dedup/digest, WAL journal, `Watcher` quiescence) with zero image decode/develop or workflow logic.
   - `mudroom-edit` / `libimg` execute pure-image transforms (`SmartProxy` generation, `StyleProfile` develop, `libimg.dag@v1` export sinks) over caller-provided buffers/paths.
   - `mudroom-ui` (`I/O` View) and `mud io` CLI orchestrate an optional **post-filter / post-path-transform `PipelineAttachment`** attached to an Ingest route or `WatcherSpec`.
2. **Design requirements to resolve before coding:**
   - **Failure isolation & durability:** A pipeline failure (e.g., corrupt sidecar, missing LUT, or GPU budget exceeded) MUST NOT abort or roll back durable raw original ingest commits.
   - **Idempotency key:** Key derived artifacts by `(asset_id, pipeline_spec_blake3)` so watcher re-scans and resumed WAL transfers never re-run identical pipelines redundantly.
   - **Artifact registration & destinations:** Clarify whether pipeline outputs register as derived `Variant`s / `Artifact`s in `mudroom-catalog` and whether they write to the same `M -> N` destination Locations or dedicated derivative destination Location(s).
   - **Resource & foreground isolation:** Execute pipelines on a bounded worker pool yielding via `IdleSyncPolicy` / `FgGuard` so interactive `LoupeDetailView` / `Edit` responsiveness is never starved during bulk card ingest.

---

## 2. Agentic Culling Filter Provider (Queued Filter Requests)

- **Requested context:** Manual and watcher imports enqueue filter requests (`CullFilterRequest`) before path transformations and `M -> N` destination transfers run. Currently, **Human** culling (`I/O -> Cull`, Photo-Mechanic-speed contact sheet / shared `LoupeDetailView` / `CompareView`) fulfills these requests. In the future, an **Agentic Culling filter provider** should also be able to fulfill or pre-populate queued filter requests automatically (scoring bursts, flagging technical rejects, or proposing picks for quick human sign-off).
- **Related spec:** [`specs/io-view.md`](specs/io-view.md) (§5 Watchers, §6 `M -> N` Ingest Pipeline Order, §7 `I/O -> Cull`) and [`specs/architecture.md`](specs/architecture.md) (§1.1 Engine vs. View Boundary, §2 Step 2 token-minimal agent hook).
- **Why deferred:** Land rock-solid, zero-stutter Photo-Mechanic-speed human culling and `M -> N` ingest first before introducing autonomous/semi-autonomous agentic filter providers.

### Intended Architectural Seam (For Future Implementation)

1. **Pluggable `CullFilterProvider` in `mudroom-ui` / `mudroom-cli` (never inside `mudroom-io` or `mudroom-catalog`):**
   - `Human` provider opens the queued request directly in `I/O -> Cull`.
   - Future `Agentic` provider feeds `libimg_ops::compute_cull_telemetry` + compact `256–384 px` contact sheets / NDJSON manifests (`libimg.probe@v1`) to an agent and writes **reviewable proposal KV tags** (never silently deleting originals or overwriting explicit `Human` picks, per `mudroom-catalog` HLC/CRDT `Human > Auto` provenance).
2. **Design requirements to resolve before coding:**
   - **Approval gate before `Move` / destructive transforms:** Decide whether an `Agentic` filter pass can auto-advance `Copy` ingests directly or always pauses at a 1-click human confirmation gate before `PathTransform` + `M -> N` commit.
   - **Offline & budget guards:** Ensure agentic culling degrades gracefully to local deterministic `compute_cull_telemetry` thresholds + `Human` fallback when offline or over token/time budget.

---

## 3. Unified Omnibox (`Cmd/Ctrl+K` / `/`) Across All Views

- **Requested context:** Provide a single fast **Omnibox** command, query, navigation, and action palette (`Cmd/Ctrl+K` or `/`) reachable from every Mudroom View (`I/O`, `Catalog`, `Edit`, `Settings`, `Search`, `People`).
- **Related specs:** [`specs/catalog-view.md`](specs/catalog-view.md) (§6 instant `search_dsl` bar & 1-click Smart Collections), [`specs/ui-platforms.md`](specs/ui-platforms.md) (§2.5 `Settings` View & Keyboard Shortcuts registry), [`specs/search-and-tags.md`](specs/search-and-tags.md) (`mudroom_core::search_dsl`).
- **Why deferred:** Ship core `I/O`, `Catalog` (`ContactSheetGrid`, Tag Hierarchy Explorer, Search DSL bar), `Edit`, and `Settings` (Keyboard Shortcuts) cleanly first before adding a cross-view fuzzy command/query multiplexer.

### Intended Architectural Seam (For Future Implementation)

1. **Pure `OmniboxState` in `mudroom-ui-core` (`wasm32`-clean, zero UI-thread I/O):**
   - Aggregates: (a) **View/Action Commands** (sourced from the same `Settings` `ShortcutMap` action registry so command names, bindings, and disabled reasons stay single-source), (b) **Navigation Jumps** (`Locations`, `Collections`, `TagPath`s, `PersonId`s, `Repos`), and (c) **Live `search_dsl` Queries & Quick-Apply Tag Actions** (`tag:...`, `Save as Smart Collection`, `Send to Edit`).
   - Preserves strict engine separation: `mudroom-catalog` and `mudroom-io` stay completely unaware of Omnibox commands, palettes, or keybindings.
2. **Design & ergonomics requirements to resolve before coding:**
   - **Disambiguation & fast prefixes:** Clean mode routing between action commands (`>Sync All`, `>Reset Shortcuts`), jumps (`#Kyoto`, `@Alice`, `@StudioNVMe`), and inline `search_dsl` filtering without hijacking text inputs or rapid single-key `I/O -> Cull` hotkeys (`P/X/U/0-5`).
   - **Mobile & touch parity:** Surface the Omnibox trigger as a `>= 44x44 pt` top/thumb search-and-command pill on `CompactMobile` / `CompactLandscape` with `KeyboardInset`-safe bottom-sheet results.
