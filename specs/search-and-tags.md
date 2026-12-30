---
title: Unified Typed-Tag Model & Search Query DSL
status: active
summary: Typed tags (Number, Timestamp, Geo, Region, Vector), inequalities and range sugar, SmartPredicate compilation, and pluggable index hooks.
updated: 2026-12-30
---

# Unified Typed-Tag Model & Search Query DSL

- **Status:** `active` — Approved for Wave 1 implementation (`mudroom-core::search_dsl`, typed-tag CRDT provenance, SQLite/Postgres pushdown, and `mud catalog search` / `tag` CLI).
- **Companion specs:** [`architecture.md`](architecture.md) (catalog & `.xmp` truth), [`people-search.md`](people-search.md) (face regions, provenance, and background passes), [`ui-platforms.md`](ui-platforms.md) (`mudroom-ui` default views and view-owned tag bindings).
- **Grounded codebase surfaces:** `crates/mudroom-catalog/src/model.rs` (`TagPath`, `AssetMetadata`, `SmartPredicate`), `crates/mudroom-catalog/src/crdt.rs` (`AssetCrdt`, `CatalogOp`), `crates/mudroom-catalog/src/store.rs` (`CatalogSearchQuery`, `CatalogStore`, `SQLite FTS5`), `crates/mudroom-catalog/src/postgres_store.rs` (`PostgresCatalogStore`), and `crates/mudroom-ui-core/src/catalog.rs`.

---

## 1. Design Thesis: Everything Boils Down to Typed Tags

Rather than building isolated search engines for EXIF fields, user keywords,
People, locations, and semantic embeddings, Mudroom models **every searchable
property of an asset as a typed tag assertion** (either materialized directly
from canonical `AssetMetadata` fields or attached as explicit/auto-generated tag
entries), paired with **syntactic sugar** in a unified Query DSL.

This yields three concrete properties:

1. **One composable query language** across the Catalog search bar, CLI (`mud catalog search`), smart albums (`CollectionKind::Smart`), and agent queries (`person:Alice aperture:<=2.0 captured:2026-06-01..2026-06-30 -flag:reject`).
2. **One provenance & CRDT model** covering both human-curated tags and background pipeline assertions (`Auto`, `Human`, `Rejected` tombstone) so users can inspect, correct, or suppress any machine tag without background jobs clobbering edits.
3. **One pluggable index interface** (`CatalogStore` SQLite `WAL + FTS5`, `PostgresCatalogStore`, and `wasm32`-clean in-memory query evaluation) where new capabilities (People search, EXIF facets, Geo radius, Semantic vector similarity) register a `TagSchemaProvider` and index hook without rewriting the query parser or UI shell.

### 1.1 Strict Catalog vs. View Separation

`mudroom-catalog` is strictly a **raw, view-agnostic typed key-value tag store**
(plus assets, edits, collections, and CRDT provenance):

- **`mudroom-catalog` stores raw KV assertions only:** It persists `TagKey`/`TagValue` entries (`cull|flag`, `cull|label`, `cull|rating`, `ingest|batch`, `ingest|source`, `ingest|at`, custom `<namespace>|<key>`) and their `Human`/`Auto`/`Rejected` provenance. It **MUST NOT** store view definitions, view layouts, hotkey/control bindings, staging-lane schemas, or single-slot workflow buckets (`Previous Import`, `Inbox`, `Edit Queue`).
- **Views own their tag bindings & predicates:** Every view (`mudroom-ui-core` / `mudroom-ui` — the default set of views shipped with Mudroom — as well as custom UI or CLI views) declares which exact `TagKey`s, `TagValue` domains, and `SmartPredicate` queries it reads, renders, and writes. For example, one culling view may read and write only `cull|flag`, another select view may use only `cull|label` colors, a combined triage view may compose `cull|flag` + `cull|label` + `cull|rating`, and a multi-batch ingest queue view may group/filter on `ingest|batch` + `ingest|at` — all without `mudroom-catalog` knowing about any view.
- **`mudroom-io` ingest provenance tags:** `mudroom-io`'s `io <-> catalog` ingest hook may stamp raw, view-agnostic ingest provenance KV tags (`ingest|batch`, `ingest|source`, `ingest|at`) onto ingested assets without embedding view or staging-lane semantics into `mudroom-io` or `mudroom-catalog`.

---

## 2. Typed Tag Data Model

### 2.1 `TagKey` & Namespaces

Every typed assertion is addressed by a normalized `TagKey` (`namespace`,
`name`), canonicalized as `<namespace>|<name>` (for example `exif|iso`,
`kw|Place|Japan`, `person|Alice`) and accepting `<namespace>.<name>`
shorthand at user boundaries (`exif.iso`, `semantic.scene`, `person.alice`),
preserving clean interoperability with Mudroom's hierarchical pipe-delimited
`TagPath` (`A|B|C` in `crates/mudroom-catalog/src/model.rs`):

| Namespace | Examples | Source / Backing |
| :--- | :--- | :--- |
| `kw` *(default)* | `Place\|Japan\|Kyoto`, `sunset` | User & imported `dc:subject` / `lr:hierarchicalSubject` (`TagPath`) |
| `person` | `person\|Alice`, `person\|cluster:c_019a` | People & face-region assignments ([`people-search.md`](people-search.md)) |
| `exif` | `exif\|iso`, `exif\|aperture`, `exif\|focal_mm`, `exif\|shutter_s`, `exif\|camera`, `exif\|lens` | Canonical `AssetMetadata` + extended EXIF projection |
| `cull` | `cull\|rating`, `cull\|flag`, `cull\|label`, `cull\|sharpness` | `Rating`, `Flag`, `ColorLabel`, programmatic cull telemetry (raw KV values; views decide which keys to read/write) |
| `ingest` | `ingest\|batch`, `ingest\|source`, `ingest\|at` | Raw ingest provenance stamped by `mudroom-io` via the `io <-> catalog` ingest hook (no view/bucket semantics) |
| `geo` | `geo\|coords`, `geo\|country`, `geo\|city`, `geo\|place` | `GpsCoords`, `IptcCore`, reverse-geocoded hierarchy |
| `time` | `time\|captured`, `time\|ingested`, `time\|year` | `capture_time`, journal/event HLC timestamps |
| `region` | `region\|face`, `region\|pet`, `region\|object` | Normalized `[x, y, w, h]` image regions (`mwg-rs:Regions`) |
| `semantic` | `semantic\|clip_v1`, `semantic\|scene\|beach` | Background embedding vectors & auto-classified concepts |
| `pass` | `pass\|unnamed_faces`, `pass\|face_count`, `pass\|auto_pending` | Derived counts/status from pipeline passes |
| `<custom>` | `client\|approval`, `workflow\|select`, `ns\|key` | Arbitrary view-defined or user-defined typed KV tags queried directly via `TagKey` / `SmartPredicate` without catalog schema changes |

### 2.2 `TagKind` & `TagValue` Variants

```rust
pub enum TagKind {
    Keyword,   // Hierarchical string path (`A|B|C`)
    Number,    // Finite f64 or i64 with optional display unit (mm, ev, s, iso, px)
    Timestamp, // UTC epoch millis + optional original timezone offset_minutes
    Geo,       // WGS84 (lat, lon) + optional accuracy/altitude
    Region,    // Normalized [x, y, w, h] in [0.0, 1.0] (oriented space) + label/ref
    Vector,    // Fixed-dim f32 embedding keyed by (model_id, model_version)
}
```

Validation invariants (matching `crates/mudroom-catalog/src/model.rs` rules):

- `Number` rejects `NaN` and `±inf` at deserialization and ingest boundaries.
- `Timestamp` parses ISO-8601/RFC-3339 and EXIF `YYYY:MM:DD HH:MM:SS` into canonical `utc_ms: i64` while keeping `offset_minutes: Option<i16>` so local-time queries (`hour:17..19` golden hour) remain accurate.
- `Geo` requires finite `lat in -90.0..=90.0` and `lon in -180.0..=180.0`.
- `Region` requires `[x, y, w, h]` in `[0.0, 1.0]` with `w > 0.0`, `h > 0.0`, `x + w <= 1.0`, `y + h <= 1.0` (canonicalized as top-left `(x, y, w, h)` internally and converted symmetrically to/from MWG center `(cx, cy, w, h)` at the XMP boundary).
- `Vector` tags are **index-derived** (stored in local/Postgres index tables keyed by `(asset_blake3, model_id, model_version)` and never serialized into `.xmp` sidecars or `events/*.ndjson` CRDT logs).

### 2.3 Assertion Provenance

Non-derived tag and region assertions carry explicit provenance (detailed in
[`people-search.md`](people-search.md)):

- `Human { actor_id }` — Created, confirmed, or renamed by a user.
- `Auto { model, model_version, confidence }` — Emitted by a background pipeline pass (`confidence in 0.0..=1.0`).
- `Rejected { actor_id, reason }` — Explicit user dismissal tombstone preventing re-emission by future `Auto` runs.

---

## 3. Search Query DSL & Syntactic Sugar

The zero-I/O DSL parser and AST (`ParsedQuery`) live in `mudroom-core` (which
is strictly zero-I/O and compiled for `wasm32-unknown-unknown`, unlike
`mudroom-catalog` which currently pulls in native `rusqlite`/`tokio`/`rustls`
and is `cfg(not(target_arch = "wasm32"))`-gated in `mudroom-ui-core`) so the
native desktop app, `wasm32` PWA, CLI, and `CollectionKind::Smart` share exact
parse/validation behavior with zero backend drift. (Any future `wasm32`-shared
evaluator over `Asset` either stays in `mudroom-core` or requires splitting
`mudroom-catalog`'s pure model/predicates from its native I/O crates.)

### 3.1 Grammar & Operators

| Construct | Syntax Examples | Lowered Meaning |
| :--- | :--- | :--- |
| Free text | `kyoto`, `"blue hour"` | `FTS5` / tokenized match across filename, title, caption, tags, camera, lens, locations |
| Tag / keyword | `tag:Place\|Japan`, `tag:Japan\|*`, `#street` | Exact `TagPath` or `TagSubtree` when suffixed with `\|*` (or prefix shorthand) |
| Person sugar | `person:Alice`, `person:"Alice Kim"`, `person:*` | `person\|Alice` match (any named person for `person:*`); `person:Alice@human` restricts to `Human` provenance |
| Equality / inequality | `rating:>=4`, `iso:<800`, `aperture:<=2.0`, `flag:!=reject`, `flag:any`, `flag:unflagged` | Typed `Number` / `Timestamp` / `Keyword` comparison (`:`, `=`, `!=`, `>=`, `>`, `<=`, `<`) |
| Inclusive range | `focal_mm:35..85`, `rating:3..5`, `captured:2026-06-01..2026-06-30` | Desugars to `(key >= a AND key <= b)`; half-open `a..<b` supported for numbers/dates |
| Geo proximity | `near:37.7749,-122.4194:10km`, `near:37.7749,-122.4194:5mi` | Haversine / bounding-box prefilter + exact distance check (requires explicit `lat,lon`; place-name geocoding queued for Wave 2) |
| Semantic search | `similar:"golden hour portrait"`, `similar:asset:<blake3>` | Reserved Wave 3 `VectorIndex` KNN clause (currently fails fast with an explicit Wave 3 unsupported diagnostic) |
| Provenance filter | `source:human`, `source:auto`, `source:rejected`, `confidence:>=0.75` | Filters assertions by provenance/confidence (powers auto-tag review queues) |
| Presence / missing | `has:gps`, `has:location`, `has:title`, `has:camera`, `missing:gps`, `endpoint:s3://` | Structural attribute checks (`HasPresentLocation`, `EndpointPrefix`, `HasField`) |
| Boolean logic | `A B`, `A OR B`, `-C`, `NOT C`, `(A OR B) -C` | `And`, `Or`, `Not` (`AND` binds tighter than `OR`; whitespace = implicit `AND`) |

CLI surfaces (`crates/mudroom-cli/src/catalog.rs`):
- `mud catalog search` accepts the unified DSL query plus facet overrides, `--explain` (printing parsed AST, `SmartPredicate`, SQL, and redacted bound parameters), `--save-smart <name>` (refusing to overwrite non-smart collections), `--sort`, and `--format`.
- `mud catalog tag` exposes `list` (`--source human|auto|rejected|canonical`), `set`, `auto`, `confirm` (`--value` optional; promotes an active tag when omitted), `reject`, and `remove`.

### 3.2 Canonical Shorthand Aliases

Common photography keys map cleanly without requiring full namespace prefixes:

- `rating:` -> `cull|rating` (`-1..=5`)
- `flag:` -> `cull|flag` (`pick`, `reject`, `none`)
- `label:` -> `cull|label` (case-insensitive `ColorLabel`)
- `camera:` -> `exif|camera` (substring across `camera_make` + `camera_model`)
- `lens:` -> `exif|lens`
- `iso:`, `aperture:`, `shutter:`, `focal_mm:` -> `exif|*` numeric tags
- `captured:` -> `time|captured`
- `person:` -> `person|*` (accepts display name, person ID, or `unassigned`)
- `place:` -> `geo|place` (hierarchical subtree match)

---

## 4. `SmartPredicate` Compilation & Storage Backends

### 4.1 Extending `SmartPredicate`

`crates/mudroom-catalog/src/model.rs` defines `SmartPredicate` (preserving
backward compatibility with all existing JSON variants while adding typed-tag
variants directly to the enum):

```rust
// Additive SmartPredicate variants (all existing variants remain unchanged)
pub enum NumberOp { Lt, Lte, Eq, Neq, Gte, Gt }

pub enum SmartPredicate {
    // ... existing variants: And, Or, Not, RatingGte, RatingEq, FlagIs,
    //     ColorLabelIs, HasTag, TagSubtree, CameraContains, EndpointPrefix,
    //     HasPresentLocation
    NumberCmp { key: TagKey, op: NumberOp, value: f64 },
    TimestampCmp { key: TagKey, op: NumberOp, utc_ms: i64 },
    TimestampRange {
        key: TagKey,
        start_utc_ms: Option<i64>,
        end_utc_ms: Option<i64>,
        end_inclusive: bool,
    },
    GeoRadius { lat: f64, lon: f64, radius_meters: f64 },
    PersonMatch { query: String, provenance: Option<ProvenanceKind> },
    ProvenanceFilter {
        namespace: Option<String>,
        source: Option<ProvenanceKind>,
        min_confidence: Option<f32>,
        max_confidence: Option<f32>,
    },
    KeywordMatch {
        key: TagKey,
        mode: KeywordMatchMode,
        value: String,
        provenance: Option<ProvenanceKind>,
    },
    CopiesCmp { op: NumberOp, count: u32 },
    TextQuery(String),
    HasField(AssetFieldKind),
    CollectionMatch(String),
    LocationContains(String),
    LensContains(String),
}
```

Every boolean clause in `ParsedQuery` compiles deterministically via
`SmartPredicate::from_parsed_query` into a `SmartPredicate` AST with the
max-depth guard (`<= 32`):

1. **Zero-cost smart albums:** `CollectionKind::Smart` stores the compiled `SmartPredicate` directly.
2. **Exact evaluator parity:** `SmartPredicate::matches_in(&Asset, &CatalogState)` evaluates identically to SQLite/Postgres pushdown queries (`SmartPredicate::matches(&Asset)` delegates to `matches_in` with an empty state). (`wasm32` clients stay on `mudroom-core::search_dsl` or delegate `CatalogState` queries to the native backend.)

### 4.2 Index Pushdown (`SQLite` + `Postgres`)

1. **SQLite Cache (`crates/mudroom-catalog/src/store.rs`, cache schema `v2` with automatic `v1 -> v2` migration):**
   - Materializes `typed_tags` (`asset_id`, `tag_key`, `namespace`, `kind`, `text_val`, `num_val`, `ts_ms`, `lat`, `lon`, `source`, `confidence`) with covering indexes `(tag_key, num_val)`, `(tag_key, ts_ms)`, `(tag_key, text_val)`, `(namespace, source, confidence)`, and `(lat, lon)`.
   - Keeps `catalog_fts` (`FTS5`, `unicode61`) for free-text clauses (combining `catalog_fts` `asset_id` sets with `typed_tags` / `assets` SQL predicates).
   - `asset_regions` (`region_id`, `asset_id`, `kind`, `x`, `y`, `w`, `h`, `person_id`, `cluster_id`, `source`, `confidence`) is queued with `people-search.md` (Wave 2).
2. **Postgres Hub (`crates/mudroom-catalog/src/postgres_store.rs`):**
   - Mirrors `typed_tags` in `POSTGRES_SCHEMA_STATEMENTS` with `B-tree` indexes and typed bound parameters (`PgParam`). (`asset_regions` and optional `asset_embeddings` / `pgvector` side-tables are queued for Waves 2–3.)
3. **Cache Rebuildability Invariant:**
   - Deleting `cache.sqlite` or rebuilding a Postgres projection from `CanonicalCatalogSnapshot` + `events/*.ndjson` + `.xmp` sidecars MUST reproduce 100% of `Keyword`, `Number`, `Timestamp`, and `Geo` search state.

---

## 5. Pluggable Extension Hooks (EXIF, People, Semantic, Custom)

New search domains plug in through two minimal contracts (strictly outside
`libimg` pure-image crates):

1. **`TagSchemaProvider`:** Declares namespace keys, `TagKind`, canonical unit/normalization rules, and optional DSL shorthand aliases (`exif`, `person`, `semantic`, `cull`).
2. **`PipelinePass` (see [`people-search.md`](people-search.md) §6):**
   - Keyed by `(pass_id, model_version)`.
   - Receives read-only `Asset` metadata + bounded Tier-1 proxy image bytes (never raw originals unless explicitly opted in).
   - Emits typed tag / region / vector proposals marked `TagProvenance::Auto` through CRDT merge rules that never override `Human` edits or `Rejected` tombstones.

---

## 6. Rollout Roadmap

- **`[P0]` DSL Parser + `SmartPredicate` Typed Extensions:** Zero-I/O parser in `mudroom-core` (with pure `SmartPredicate` AST evaluation shared across native and `wasm32`), unit tests for inequalities, ranges, booleans, and `SmartPredicate::matches_in` parity.
- **`[P1]` SQLite + Postgres `typed_tags` Projection & UI Search Bar:** Materialize `typed_tags` in `CatalogStore` / `PostgresCatalogStore`, surface query autocomplete + inline syntax chips in `mudroom-ui-core` / `mudroom-ui`.
- **`[P1]` People Search Integration:** Wire `person:`, `unnamed_faces:`, and `mwg-rs:Regions` per [`people-search.md`](people-search.md).
- **`[P2]` Semantic Vector Index Hook:** Optional local ONNX/embedding pass + `similar:"..."` KNN fusion with typed-tag prefiltering.
