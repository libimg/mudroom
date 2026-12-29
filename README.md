# Mudroom

Fast, local-first, agent-friendly photo ingest and transport engine built on [`libimg`](https://github.com/libimg/libimg).

> **Scope (M1 Wave 1):** This release delivers **transport, watchers, and path transforms only** (plus a minimal SQLite `WAL` checkpoint/`seen` journal for safe resume and restart deduplication). Photo catalog, `FTS5` search, `.xmp` sidecar management, cull, edit, and publish layers are deferred for later waves; see [`docs/SPEC.md`](docs/SPEC.md) and [`docs/ADAPTERS.md`](docs/ADAPTERS.md) for the broader reference design.

Mudroom keeps a strict boundary between pure-image primitives (`libimg`), pure zero-I/O domain logic (`mudroom-core`), physical movement (`mudroom-transport`), and thin UI surfaces (`mudroom-cli`).

## Workspace

| Crate | Responsibility |
| :--- | :--- |
| `crates/mudroom-core` | Strictly zero-I/O transport, watcher, and transform domain types (native + `wasm32-unknown-unknown`), `.mudroom.toml` rule configuration, and deterministic `PathTransform` with fail-closed traversal jail. |
| `crates/mudroom-transport` | Dual-mode `SourceEndpoint` / `DestEndpoint` traits over `libimg-io` (`open_stream` single-read `HeaderRing` + `MultiSink` + `blake3` + atomic staged commit; `open_random` `ByteSource` + `RangeCoalescer`), built-in `file://` and `http(s)://` adapters (seams ready for `smb://`, `s3://`, `sftp://`), 4-pool bounded-backpressure engine with foreground priority (`transfer_one` / `open_random` ahead of `transfer_batch`), unified `notify` + HTTP `ETag` `Watcher` with a quiescence gate, and a minimal SQLite `WAL` checkpoint/`seen` journal (`SqliteJournal` / `BatchedJournal`). |
| `crates/mudroom-cli` | Thin `mudroom` binary exposing `plan`, `copy`, `move`, `watch`, `preview-remote`, and `status` (all supporting `--json`). |

## Architecture Highlights

- **Single-read, bit-accurate `1 -> N` ingest:** `open_stream` reads each source byte once into a bounded `HeaderRing` (`64–256 KiB`) for zero-pixel EXIF probing (`libimg-codec`), fans out through `libimg-io::MultiSink` (`TeeFanout::Parallel`, `TeeErrorPolicy::BestEffort`), computes a streaming `blake3` digest, verifies exact byte counts, and commits each destination atomically (staging -> verify -> rename/abort).
- **Random-access streaming previews:** `open_random` returns a `RangeCoalescer`-backed `Arc<dyn libimg_io::ByteSource>` with `Accept-Ranges` / `Content-Range` / `ETag` validation and configurable fallback policy for servers without `Range` support.
- **4-pool concurrency:** (1) adaptive per-source read pool (`Sequential` 1–2 vs `Parallel` up to 32, plus intra-file ranged prefetch on seekable sources) with a reserved foreground priority lane, (2) dedicated `rayon` CPU pool for header probing, transforms, and parallel `blake3`, (3) independent per-destination bounded `MultiSink` write queues with URI-ordered permit acquisition, and (4) a single-writer batched SQLite `WAL` journal actor.
- **Quiescence-gated watching:** Local `notify` + recursive walk and remote HTTP `ETag`/`If-None-Match` polling hold observed entries until `(size_bytes, mtime_ns, etag)` stay unchanged across the debounce window, deduplicating against the durable SQLite `seen` cursor.

## Quick Start

```bash
# Preview destination paths without copying bytes
cargo run -p mudroom-cli -- plan file:///path/to/card file:///path/to/archive \
  --template "{yyyy}/{mm}/{dd}/{camera}/{stem}.{ext_lower}" --json

# Copy 1-to-N with durable checkpoint/resume journal
cargo run -p mudroom-cli -- copy file:///path/to/card \
  file:///path/to/nvme file:///path/to/backup \
  --db ./mudroom.db --template "{yyyy}/{mm}/{dd}/{stem}.{ext_lower}"

# Watch a local directory or HTTP index and ingest once files stabilize
cargo run -p mudroom-cli -- watch file:///path/to/drop file:///path/to/archive \
  --db ./mudroom.db --quiescence-ms 500

# Probe a remote object over HTTP Range without downloading the full file
cargo run -p mudroom-cli -- preview-remote https://example.com/photos/frame.jpg --json

# Inspect transport journal status
cargo run -p mudroom-cli -- status --db ./mudroom.db --json
```

## Development

Upstream `libimg` crates are pinned by git revision in `Cargo.toml`. For local co-development against a sibling `../libimg` checkout, copy `.cargo/config.toml.example` to `.cargo/config.toml` (gitignored).

```bash
cargo fmt --all -- --check
cargo check -p mudroom-core --target wasm32-unknown-unknown
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

## Specifications

- [`docs/SPEC.md`](docs/SPEC.md) — End-to-end photo pipeline and catalog specification.
- [`docs/ADAPTERS.md`](docs/ADAPTERS.md) — Bidirectional catalog and sidecar adapter specification.

## License

Licensed under the [Apache License, Version 2.0](LICENSE).
