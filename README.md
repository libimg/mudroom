# Mudroom

Fast, local-first, agent-friendly photo ingest and transport engine built on [`libimg`](https://github.com/libimg/libimg).

> **Scope (M1):** This release delivers **transport, watchers, and path transforms only** (plus a minimal SQLite `WAL` checkpoint/`seen` journal for safe resume and restart deduplication). Photo catalog, `FTS5` search, `.xmp` sidecar management, cull, edit, and publish layers are deferred for later waves; see [`docs/SPEC.md`](docs/SPEC.md) and [`docs/ADAPTERS.md`](docs/ADAPTERS.md) for the broader reference design.

Mudroom keeps a strict boundary between pure-image primitives (`libimg`), pure zero-I/O domain logic (`mudroom-core`), physical movement (`mudroom-transport`), and thin UI surfaces (`mudroom-cli`).

## Workspace

| Crate | Responsibility |
| :--- | :--- |
| `crates/mudroom-core` | Strictly zero-I/O transport, watcher, and transform domain types (native + `wasm32-unknown-unknown`), `.mudroom.toml` rule configuration with `ResourcePreset` (`quiet`/`balanced`/`ludicrous`), `FastCopyMode` (`auto`/`always`/`never`), strict human byte/rate parsers, and deterministic `PathTransform` with fail-closed traversal jail. |
| `crates/mudroom-transport` | Thin `SourceEndpoint` / `DestEndpoint` traits composing `libimg-io` directly (`TransportContext`, `SlabPool`, `IoBudget`, `RateLimiter`, `CancellationToken`, `stream_header_then_tee`, `MultiSink`, `StripedReader`, `copy_file_fast`, `blake3`, and atomic staged commit; `open_random` `ByteSource` composable with `libimg_io::read_vectored_coalesced`), built-in `file://`, pooled `http(s)://`, and pure-Rust `sftp://` / `smb://` adapters (seam ready for `s3://`), scoped-worker `TransportEngine` with foreground priority (`SlabPriority::Priority` for `transfer_one` / `open_random` ahead of `SlabPriority::Bulk` `transfer_batch`), unified `notify` + HTTP `ETag` `Watcher` with a quiescence gate, minimal SQLite `WAL` `SeenStore`, and feature-gated `bench` harness. |
| `crates/mudroom-cli` | Thin `mudroom` binary exposing `plan`, `copy`, `move`, `watch`, `preview-remote`, `status`, and `bench` (all supporting `--json`, plus `--preset`, `--max-ram`, `--max-mbps`, `--max-iops`, `--fast-copy`, and `--stripe-threshold` on `copy`/`move`/`watch`/`bench`). |

## Architecture Highlights

- **Single-read, bit-accurate `1 -> N` ingest & fast paths:** Uses `libimg_io::stream_header_then_tee` for zero-pixel EXIF probing (`libimg-codec`) only when `PathTransform::needs_header_probe_for` requires EXIF tokens, skips header buffering otherwise, composes `libimg_io::copy_file_fast` (staged copy + pooled `blake3` verify) for eligible unthrottled `1 -> 1` same-filesystem `file://` transfers, `libimg_io::StripedReader` for large seekable files (`>= stripe_threshold_bytes` across `1 -> 1` `file://` and HTTP `Range` with fail-closed `ETag` drift detection), and `libimg_io::MultiSink` (`TeeFanout::Parallel`, `TeeErrorPolicy::BestEffort`) for fan-out, verifying exact byte counts and `blake3` before committing each destination atomically.
- **Random-access streaming previews:** `open_random` returns a seekable `Arc<dyn libimg_io::ByteSource>` (composable directly with `libimg_io::RangeCoalescer` and `read_vectored_coalesced`) with `Accept-Ranges` / `Content-Range` / `ETag` validation and configurable fallback policy for servers without `Range` support.
- **Bounded concurrency & tunable resource budgets:** Scoped batch workers bounded by per-endpoint concurrency (`1..=32`) using `libimg_io::SlabPool` priority-reserving permits (`limit + 1` with 1 reserved foreground slot) and a shared `SlabPool::with_budget` capped at `max_ram_bytes` with reserved priority slabs, `IoBudget` / `RateLimiter` smooth byte-rate and IOPS pacing with `CancellationToken` abort, inline worker-thread EXIF probing and `blake3` hashing (default worker cap `<= 16`), URI-ordered destination permit acquisition, and a `Mutex<Connection>` SQLite `WAL` `SeenStore` committing bulk checkpoints in batched `IMMEDIATE` transactions.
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

# Copy from SFTP (fail-closed known_hosts; key, SSH_AUTH_SOCK, or password env var)
SFTP_PW=... cargo run -p mudroom-cli -- copy sftp://alice@nas.local/photos \
  file:///path/to/archive --sftp-password-env SFTP_PW

# Copy to SMB2/3 (embedded URI passwords are rejected; credentials come from env var)
SMB_PW=... cargo run -p mudroom-cli -- copy file:///path/to/card \
  "smb://WORKGROUP;alice@nas.local/photos/2026" --smb-password-env SMB_PW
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
