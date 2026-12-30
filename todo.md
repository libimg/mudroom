# Mudroom Deferred Work & Future Backlog (`todo.md`)

This file tracks intentionally deferred capabilities scoped out of current implementation slices so active specs and crates stay focused, honest, and free of dead stubs.

## 1. Attach Arbitrary Image Pipelines to Ingest & Watchers

- **Requested context:** Ingest routes and automated watchers should eventually be able to attach arbitrary image processing pipelines (e.g., `libimg` `libimg.dag@v1` graphs, fitted `StyleProfile` recipes, `mudroom-edit` presets, or external filter DAG hooks) alongside `1 -> N` byte movement.
- **Related spec:** [`specs/io-view.md`](specs/io-view.md) (§5 Watchers CRUD, §6 Ingest Composer) and [`specs/architecture.md`](specs/architecture.md) (§1.1 Engine vs. View Boundary, §4 `libimg` primitives).
- **Why deferred:** Keep `I/O` View Foundations (Locations CRUD, offline file/path index, Git-model multi-repo sync, read-through cache, Watcher CRUD, and byte-exact Ingest Composer) clean, verifiable, and free of speculative stub hooks.

### Intended Architectural Seam (For Future Implementation)

1. **Preserve the `mudroom-io` / `mudroom-edit` / `mudroom-ui` boundary:**
   - `mudroom-io` MUST remain pure byte transport (`1 -> N` tee, `blake3` digest, WAL journal, `Watcher` quiescence) with zero image decode/develop or workflow logic.
   - `mudroom-edit` / `libimg` execute pure-image transforms (`SmartProxy` generation, `StyleProfile` develop, `libimg.dag@v1` export sinks) over caller-provided buffers/paths.
   - `mudroom-ui` (`I/O` View) and `mud io` CLI orchestrate an optional **post-commit / tee-branch `PipelineAttachment`** attached to an Ingest route or `WatcherSpec`.
2. **Design requirements to resolve before coding:**
   - **Failure isolation & durability:** A pipeline failure (e.g., corrupt sidecar, missing LUT, or GPU budget exceeded) MUST NOT abort or roll back durable raw original ingest commits.
   - **Idempotency key:** Key derived artifacts by `(asset_id, pipeline_spec_blake3)` so watcher re-scans and resumed WAL transfers never re-run identical pipelines redundantly.
   - **Artifact registration & destinations:** Clarify whether pipeline outputs register as derived `Variant`s / `Artifact`s in `mudroom-catalog` and whether they write to the same `1 -> N` destination Locations or dedicated derivative destination Location(s).
   - **Resource & foreground isolation:** Execute pipelines on a bounded worker pool yielding via `IdleSyncPolicy` / `FgGuard` so interactive `Edit` loupe responsiveness is never starved during bulk card ingest.
