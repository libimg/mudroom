# Mudroom

Fast, local-first, agent-friendly photo ingest and transport engine built on [`libimg`](https://github.com/libimg/libimg).

> **Scope (M1 Wave 1):** This release delivers **transport, watchers, and path transforms only** (plus a minimal SQLite `WAL` checkpoint/`seen` journal for safe resume and restart deduplication). Photo catalog, `FTS5` search, `.xmp` sidecar management, cull, edit, and publish layers are deferred for later waves; see [`docs/SPEC.md`](docs/SPEC.md) and [`docs/ADAPTERS.md`](docs/ADAPTERS.md) for the broader reference design.

Mudroom keeps a strict boundary between pure-image primitives (`libimg`), pure zero-I/O domain logic (`mudroom-core`), physical movement (`mudroom-transport`), and thin UI surfaces (`mudroom-cli`).

## Workspace

| Crate | Responsibility |
| :--- | :--- |
| `crates/mudroom-core` | Strictly zero-I/O transport, watcher, and transform domain types (native + `wasm32-unknown-unknown`), `.mudroom.toml` rule configuration, and deterministic `PathTransform` with fail-closed traversal jail. |
| `crates/mudroom-transport` | Thin `SourceEndpoint` / `DestEndpoint` traits composing `libimg-io` directly (`open_stream` single-read `HeaderRing` + `MultiSink` + `blake3` + atomic staged commit; `open_random` `ByteSource` composable with `libimg_io::read_vectored_coalesced`), built-in `file://` and pooled `http(s)://` adapters (seams ready for `smb://`, `s3://`, `sftp://`), scoped-worker `TransportEngine` with foreground priority (`transfer_one` / `open_random` ahead of `transfer_batch`), unified `notify` + HTTP `ETag` `Watcher` with a quiescence gate, minimal SQLite `WAL` `SeenStore`, and feature-gated `bench` harness. |
| `crates/mudroom-cli` | Thin `mudroom` binary exposing `plan`, `copy`, `move`, `watch`, `preview-remote`, `status`, and `bench` (all supporting `--json`). |

## Architecture Highlights

- **Single-read, bit-accurate `1 -> N` ingest:** `open_stream` reads each source byte once, peeks a bounded `HeaderRing` for zero-pixel EXIF probing (`libimg-codec`) only when `PathTransform::needs_header_probe_for` requires EXIF tokens, fans out through `libimg-io::MultiSink` (`TeeFanout::Parallel`, `TeeErrorPolicy::BestEffort`), computes a streaming `blake3` digest, verifies exact byte counts, and commits each destination atomically (staging -> verify -> rename/abort).
- **Random-access streaming previews:** `open_random` returns a seekable `Arc<dyn libimg_io::ByteSource>` (composable directly with `libimg_io::RangeCoalescer` and `read_vectored_coalesced`) with `Accept-Ranges` / `Content-Range` / `ETag` validation and configurable fallback policy for servers without `Range` support.
- **Bounded concurrency:** Scoped batch workers bounded by per-endpoint concurrency (`1..=32`) with a reserved `limit + 1` foreground priority slot, a `rayon` CPU pool capped at `<= 16` threads by default for EXIF probing and parallel `blake3`, per-destination `MultiSink` write queues with URI-ordered permit acquisition, and a `Mutex<Connection>` SQLite `WAL` `SeenStore` committing bulk checkpoints in batched `IMMEDIATE` transactions.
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

# Run deterministic baseline transport benchmarks
cargo run --release -p mudroom-cli -- bench --iterations 3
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
