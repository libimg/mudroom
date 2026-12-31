# Mudroom Specifications (`specs/`)

`specs/` is the canonical home for all Mudroom specifications, architecture
designs, and living contracts (replacing legacy `docs/`). All files here stay
strictly open-source pure with zero internal hosts, paths, handles, or secrets.

## Frontmatter Schema

Every `specs/<slug>.md` starts with minimal YAML frontmatter as its source of
truth:

```yaml
---
title: Human-Readable Spec Title
status: draft
summary: One-line description of scope and outcome.
updated: YYYY-MM-DD
---
```

Key       | Required | Meaning
--------- | -------- | -------------------------------------------------
`title`   | Yes      | Concise, single-line specification title.
`status`  | Yes      | One of `draft`, `review`, `active`, or `landed`.
`summary` | Yes      | Single-line summary matching the index row below.
`updated` | Yes      | Last substantive edit date (`YYYY-MM-DD`).

## Lifecycle States

Specs are living documents and may be updated at any stage as the system
evolves:

-   **`draft`** — Needs fleshing out (early ideas, stubs, and incomplete
    designs).
-   **`review`** — Fleshed out and awaiting review or open design decisions.
-   **`active`** — Approved and currently in progress.
-   **`landed`** — Shipped living specs and contracts, edited freely as behavior
    changes.

Keep each spec's frontmatter `status` and its section below in sync (enforced by
`verifiers/doctor.sh --strict`).

## Priority Legend

Backlog items inside roadmap specs use the following priority markers:

-   **`[P0]`**: Critical / next-up architectural or trust priority.
-   **`[P1]`**: High-value follow-up once `P0` dependencies land.
-   **`[P2]`**: Exploratory or lower-urgency capability.
-   **Human-gated**: Items under `Requires human thinking` require explicit
    owner sign-off before execution.

## Index

### `draft`

_No specs currently in `draft`._

### `review`

| Spec | Summary | Updated |
|---|---|---|
| [`catalog-view.md`](catalog-view.md) | Catalog View state, shared GPU-virtualized ContactSheetGrid, Tag Hierarchy Explorer CRUD and drag-and-drop matrix, instant search_dsl and Smart Collections, People/LinkSuggestion triage, and Publish from Catalog View. | 2026-12-31 |
| [`edit.md`](edit.md) | Query-driven bulk editing, bounded parallel proxy execution, atomic CRDT batch undo, human/agent CLI, editor matrix, and Stock Edit View. | 2026-12-31 |
| [`io-view.md`](io-view.md) | I/O View state, Locations CRUD, offline path/file index, multi-repo CRDT op-file sync and read-through cache, Watcher CRUD, Ingest Composer, Photo-Mechanic-speed Culling, and shared Loupe/Detail component. | 2026-12-31 |
| [`library-and-onboarding.md`](library-and-onboarding.md) | Store vs. Catalog terminology, zero-config local SQLite Store onboarding, append-only .ndjson.gz op-file sync, and mirror, migrate, merge, and split lifecycle operations. | 2026-12-31 |
| [`people-search.md`](people-search.md) | Better-Google-Photos people naming, mwg-rs:Regions XMP round-trip, CRDT auto/human/rejected provenance, cluster ops, and async pipeline passes. | 2026-12-31 |
| [`ui-platforms.md`](ui-platforms.md) | Native Rust Core (mud + libimg, Display-P3/HDR) + Unified TypeScript/JS Web UI (web/, Tauri-ready across Web, PWA, macOS, Linux, iOS, Android) with full REST/SSE APIs and Chrome CDP gates. | 2026-12-31 |

### `active`

| Spec | Summary | Updated |
|---|---|---|
| [`search-and-tags.md`](search-and-tags.md) | Typed tags (Number, Timestamp, Geo, Region, Vector), inequalities and range sugar, SmartPredicate compilation, and pluggable index hooks. | 2026-12-31 |

### `landed`

| Spec | Summary | Updated |
|---|---|---|
| [`adapters.md`](adapters.md) | Six-ecosystem bidirectional adapter contract, lossless XMP sidecars, and fidelity/conversion policies. | 2026-12-30 |
| [`architecture.md`](architecture.md) | Four-stage photo workflow, libimg pure-image boundary, .xmp truth, and unified SQLite + append-only .ndjson.gz Store. | 2026-12-31 |

## Deferred Backlog

- [`todo.md`](../todo.md) — Deferred future work tracked outside active implementation specs (arbitrary image transforms/pipelines on ingest routes and watchers, agentic culling filter providers, and unified cross-view Omnibox).
