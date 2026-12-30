# Mudroom

Fast, local-first, agent-friendly photo ingest and transport engine built on [`libimg`](https://github.com/libimg/libimg).

> **Scope:** Mudroom delivers zero-I/O transport/path-transform primitives (`mudroom-core`), 11-backend streaming ingest/sync (`mudroom-transport`), a CRDT + `.xmp` + SQLite/Postgres catalog (`mudroom-catalog`), unified `mudroom` CLI (`mudroom-cli`), and a native `wgpu` + installable `wasm32` PWA (`mudroom-ui`); see [`specs/README.md`](specs/README.md), [`specs/architecture.md`](specs/architecture.md), and [`specs/adapters.md`](specs/adapters.md) for the living specifications.

Mudroom keeps a strict boundary between pure-image primitives (`libimg`), pure zero-I/O domain logic (`mudroom-core`), physical movement (`mudroom-transport`), and thin UI surfaces (`mudroom-cli`).

## Workspace

| Crate | Responsibility |
| :--- | :--- |
| `crates/mudroom-core` | Strictly zero-I/O transport, watcher, and transform domain types (native + `wasm32-unknown-unknown`), `.mudroom.toml` rule configuration with `ResourcePreset` (`quiet`/`balanced`/`ludicrous`), `FastCopyMode` (`auto`/`always`/`never`), strict human byte/rate parsers, and deterministic `PathTransform` with fail-closed traversal jail. |
| `crates/mudroom-transport` | Thin `SourceEndpoint` / `DestEndpoint` traits composing `libimg-io` directly (`TransportContext`, `SlabPool`, `IoBudget`, `RateLimiter`, `CancellationToken`, `stream_header_then_tee`, `MultiSink`, `StripedReader`, `copy_file_fast`, `blake3`, and atomic staged commit; `open_random` `ByteSource` composable with `libimg_io::read_vectored_coalesced`), built-in `file://`, pooled `http(s)://`, vendor-SDK-free cloud adapters (`s3://`, `gs://`, `az://`, `gdrive://`, `dropbox://`, `box://`, `onedrive://`) over a shared origin-pinned `ureq` REST/auth layer, and pure-Rust `sftp://` / `smb://` adapters, scoped-worker `TransportEngine` with foreground priority (`SlabPriority::Priority` for `transfer_one` / `open_random` ahead of `SlabPriority::Bulk` `transfer_batch`), unified `notify` + remote `ETag` `Watcher` with a quiescence gate, minimal SQLite `WAL` `SeenStore`, and feature-gated `bench` harness. |
| `crates/mudroom-cli` | Thin `mudroom` binary exposing `io` (`plan`, `copy` / `cp`, `move` / `mv`, `watch`, `preview-remote`, `status`, `bench`), `catalog`, `doctor`, and `ui` (`--web` for the installable `wasm32` PWA + HTTP/SSE server; `--json` across automation subcommands plus `--config` / `--no-config` auto-discovery and `--preset`, `--max-ram`, `--max-mbps`, `--max-iops`, `--fast-copy`, and `--stripe-threshold` on `io copy`/`io move`/`io watch`/`io bench`). |

## Architecture Highlights

- **Single-read, bit-accurate `1 -> N` ingest & fast paths:** Uses `libimg_io::stream_header_then_tee` for zero-pixel EXIF probing (`libimg-codec`) only when `PathTransform::needs_header_probe_for` requires EXIF tokens, skips header buffering otherwise, composes `libimg_io::copy_file_fast` (staged copy + pooled `blake3` verify) for eligible unthrottled `1 -> 1` same-filesystem `file://` transfers, `libimg_io::StripedReader` for large seekable files (`>= stripe_threshold_bytes` across `1 -> 1` `file://` and HTTP `Range` with fail-closed `ETag` drift detection), and `libimg_io::MultiSink` (`TeeFanout::Parallel`, `TeeErrorPolicy::BestEffort`) for fan-out, verifying exact byte counts and `blake3` before committing each destination atomically.
- **Random-access streaming previews:** `open_random` returns a seekable `Arc<dyn libimg_io::ByteSource>` (composable directly with `libimg_io::RangeCoalescer` and `read_vectored_coalesced`) with `Accept-Ranges` / `Content-Range` / `ETag` validation and configurable fallback policy for servers without `Range` support.
- **Bounded concurrency & tunable resource budgets:** Scoped batch workers bounded by per-endpoint concurrency (`1..=32`) using `libimg_io::SlabPool` priority-reserving permits (`limit + 1` with 1 reserved foreground slot) and a shared `SlabPool::with_budget` capped at `max_ram_bytes` with reserved priority slabs, `IoBudget` / `RateLimiter` smooth byte-rate and IOPS pacing with `CancellationToken` abort, inline worker-thread EXIF probing and `blake3` hashing (default worker cap `<= 16`), URI-ordered destination permit acquisition, and a `Mutex<Connection>` SQLite `WAL` `SeenStore` committing bulk checkpoints in batched `IMMEDIATE` transactions.
- **Quiescence-gated watching:** Local `notify` + recursive walk and remote HTTP `ETag`/`If-None-Match` polling hold observed entries until `(size_bytes, mtime_ns, etag)` stay unchanged across the debounce window, deduplicating against the durable SQLite `seen` cursor.

## Quick Start

```bash
# Preview destination paths without copying bytes
cargo run -p mudroom-cli -- io plan file:///path/to/card file:///path/to/archive \
  --template "{yyyy}/{mm}/{dd}/{camera}/{stem}.{ext_lower}" --json

# Copy 1-to-N with durable checkpoint/resume journal (alias: `io cp`)
cargo run -p mudroom-cli -- io copy file:///path/to/card \
  file:///path/to/nvme file:///path/to/backup \
  --db ./mudroom.db --template "{yyyy}/{mm}/{dd}/{stem}.{ext_lower}"

# Watch a local directory or HTTP index and ingest once files stabilize
cargo run -p mudroom-cli -- io watch file:///path/to/drop file:///path/to/archive \
  --db ./mudroom.db --quiescence-ms 500

# Probe a remote object over HTTP Range without downloading the full file
cargo run -p mudroom-cli -- io preview-remote https://example.com/photos/frame.jpg --json

# Inspect transport journal status
cargo run -p mudroom-cli -- io status --db ./mudroom.db --json

# Run deterministic baseline transport benchmarks
cargo run --release -p mudroom-cli -- io bench --iterations 3

# Validate active config, audit env-var bindings (secrets never printed), and probe endpoints read-only
cargo run -p mudroom-cli -- doctor --json
cargo run -p mudroom-cli -- doctor file:///path/to/card s3://my-bucket --s3-region us-west-2

# Copy from SFTP (fail-closed known_hosts; key, SSH_AUTH_SOCK, or password env var)
SFTP_PW=... cargo run -p mudroom-cli -- io copy sftp://alice@nas.local/photos \
  file:///path/to/archive --sftp-password-env SFTP_PW

# Copy to SMB2/3 (embedded URI passwords are rejected; credentials come from env var)
SMB_PW=... cargo run -p mudroom-cli -- io copy file:///path/to/card \
  "smb://WORKGROUP;alice@nas.local/photos/2026" --smb-password-env SMB_PW

# Launch the native wgpu GPU UI (pre-populated from discovered .mudroom.toml; optional --catalog)
cargo run -p mudroom-cli -- ui --catalog /path/to/catalog

# Build the wasm32 PWA bundle and serve it with live HTTP/SSE backend API on http://127.0.0.1:7878/
bash crates/mudroom-ui/pwa/build-wasm.sh
cargo run -p mudroom-cli -- ui --web --catalog /path/to/catalog --open
```

## Configuration & Preflight (`doctor`)

When `--config` is omitted (for `io plan`, `io copy`, `io move`, `io watch`, `io preview-remote`, `io bench`, and `doctor`), `mudroom` resolves configuration in strict precedence order:

1. `--config <path>` — explicit CLI flag (fails closed if missing, unreadable, or invalid).
2. `$MUDROOM_CONFIG` — if set and non-empty (fails closed if missing, unreadable, or invalid).
3. `./.mudroom.toml` — project-local hidden config (takes deterministic precedence over `./mudroom.toml`; `doctor` warns if both exist).
4. `./mudroom.toml` — project-local config.
5. `${XDG_CONFIG_HOME:-~/.config}/mudroom/config.toml` — user-level config (skipped if absent; fails closed if unreadable or invalid TOML/schema).

Pass `--no-config` to skip `$MUDROOM_CONFIG` and all auto-discovery and force built-in defaults.

```bash
# Inspect discovered config path, env-var binding status, and read-only endpoint health
mudroom doctor --json

# Bypass $MUDROOM_CONFIG / ./.mudroom.toml and probe local + remote endpoints
mudroom doctor --no-config file:///path/to/card sftp://alice@nas.local/photos

# Override config via environment variable
MUDROOM_CONFIG=/etc/mudroom/prod.toml mudroom doctor s3://archive-bucket --json
```

`mudroom doctor` is strictly non-destructive (read-only config validation, env-var presence/absence audit without ever printing secret values, and bounded read-only endpoint probes). It exits `0` when all explicit checks pass (unconfigured optional providers are skipped) and non-zero if any explicit config or URI probe fails.

## Cloud Storage & Drive Adapters (`s3://`, `gs://`, `az://`, `gdrive://`, `dropbox://`, `box://`, `onedrive://`)

Cloud adapters run directly over Mudroom's pooled `ureq::Agent` with `max_redirects = 0`, `RedirectAuthHeaders::Never`, strict per-endpoint origin pinning, pure-Rust `hmac`/`sha2`/`sha1` signing & digests, and zero vendor SDKs. Raw secrets are never stored in `.mudroom.toml`, URIs (userinfo, ports, and query strings are rejected), or CLI flags — configure only environment variable names (or `[cloud.{s3,gcs,azure,gdrive,dropbox,box,onedrive}]` in `.mudroom.toml`).

| Scheme & URI grammar | Default auth env vars (in precedence order) | Key CLI flags |
| :--- | :--- | :--- |
| `s3://<bucket>[/<prefix>]` | `AWS_ACCESS_KEY_ID`, `AWS_SECRET_ACCESS_KEY`, optional `AWS_SESSION_TOKEN` (SigV4) | `--s3-endpoint`, `--s3-region` (default `us-east-1`), `--s3-path-style`, `--s3-access-key-env`, `--s3-secret-key-env`, `--s3-session-token-env`, `--s3-anonymous` |
| `gs://<bucket>[/<prefix>]` | `MUDROOM_GCS_TOKEN` (Bearer), or OAuth2 refresh (`MUDROOM_GCS_CLIENT_ID`, `MUDROOM_GCS_CLIENT_SECRET`, `MUDROOM_GCS_REFRESH_TOKEN`) | `--gcs-endpoint`, `--gcs-token-env`, `--gcs-oauth-token-url`, `--gcs-anonymous` |
| `az://<account>/<container>[/<prefix>]` | `MUDROOM_AZURE_TOKEN`, OAuth2 refresh (`MUDROOM_AZURE_CLIENT_ID`, `MUDROOM_AZURE_CLIENT_SECRET`, `MUDROOM_AZURE_REFRESH_TOKEN` + `--az-oauth-token-url`), `AZURE_STORAGE_SAS`, or `AZURE_STORAGE_KEY` (SharedKey); optional `AZURE_STORAGE_ACCOUNT` pins the allowed URI account | `--az-endpoint` (path-style `{endpoint}/{account}/{container}`), `--az-account-env`, `--az-token-env`, `--az-sas-env`, `--az-key-env`, `--az-oauth-token-url`, `--az-anonymous` |
| `gdrive://<my-drive\|shared-drive>[/<prefix>]` | `MUDROOM_GDRIVE_TOKEN` (Bearer), or OAuth2 refresh (`MUDROOM_GDRIVE_CLIENT_ID`, `MUDROOM_GDRIVE_CLIENT_SECRET`, `MUDROOM_GDRIVE_REFRESH_TOKEN`, optional `MUDROOM_GDRIVE_TOKEN_URL`) | `--gdrive-endpoint` (or `MUDROOM_GDRIVE_ENDPOINT`), `--gdrive-token-env`, `--gdrive-oauth-token-url` |
| `dropbox:///[<prefix>]` or `dropbox://root[/<prefix>]` | `MUDROOM_DROPBOX_TOKEN` (Bearer), or OAuth2 refresh (`MUDROOM_DROPBOX_CLIENT_ID`, `MUDROOM_DROPBOX_CLIENT_SECRET`, `MUDROOM_DROPBOX_REFRESH_TOKEN`, optional `MUDROOM_DROPBOX_TOKEN_URL`) | `--dropbox-endpoint` (or `MUDROOM_DROPBOX_ENDPOINT`), `--dropbox-content-endpoint` (or `MUDROOM_DROPBOX_CONTENT_ENDPOINT`), `--dropbox-token-env`, `--dropbox-oauth-token-url` |
| `box://<folder_id_or_root>[/<prefix>]` (`root` → `0`) | `MUDROOM_BOX_TOKEN` (Bearer), or OAuth2 refresh (`MUDROOM_BOX_CLIENT_ID`, `MUDROOM_BOX_CLIENT_SECRET`, `MUDROOM_BOX_REFRESH_TOKEN`, optional `MUDROOM_BOX_TOKEN_URL`; supports rotating refresh tokens in-memory per endpoint instance); optional `MUDROOM_BOX_ENDPOINT` / `MUDROOM_BOX_UPLOAD_ENDPOINT` | `--box-endpoint`, `--box-upload-endpoint`, `--box-token-env`, `--box-oauth-token-url` |
| `onedrive://me[/<prefix>]`, `onedrive://drives/<id>[/<prefix>]`, or `onedrive://<drive_id>[/<prefix>]` | `MUDROOM_ONEDRIVE_TOKEN` (Bearer), or OAuth2 refresh (`MUDROOM_ONEDRIVE_CLIENT_ID`, `MUDROOM_ONEDRIVE_CLIENT_SECRET`, `MUDROOM_ONEDRIVE_REFRESH_TOKEN`, optional `MUDROOM_ONEDRIVE_TOKEN_URL` / `MUDROOM_ONEDRIVE_SCOPE`); optional `MUDROOM_ONEDRIVE_ENDPOINT` | `--onedrive-endpoint`, `--onedrive-token-env`, `--onedrive-oauth-token-url` |

- **S3-compatible endpoints (MinIO, R2, Ceph):** pass `--s3-endpoint http://127.0.0.1:9000` (defaults to path-style when a custom endpoint is set or the bucket contains `.`).
- **Staged uploads (`--cloud-part-size`, default `8MiB`):** files `<= part_size` upload in a single `PutObject` / `Put Blob` / Dropbox `files/upload` (or 1-chunk GCS/Drive resumable upload); larger object-store files stream via S3 multipart, GCS resumable (`Content-Range`), or Azure `Put Block` + `Put Block List` (spooling locally only when the final key is hash-pending or the target already exists), while `gdrive://` and `dropbox://` verify a local spool before committing via Drive resumable `POST`/`PATCH` (`Content-Range`) or Dropbox `upload_session/{start,append_v2,finish}`. Failures, `ETag`/`rev` drift, and cancellation call `AbortMultipartUpload` (S3), `DELETE` the resumable session URI (GCS/Drive), seal Dropbox sessions without calling `finish`, or leave Azure blocks uncommitted. (Note: AWS S3 requires `>= 5MiB` non-final parts and GCS/Google Drive require multiples of `256KiB`.)
- **Cloud drives (`box://`, `onedrive://`):** `/content` downloads follow up to 5 `302` redirects to pre-signed CDN URLs while stripping `Authorization`/`Cookie` and rejecting `https -> http` downgrades. Box uses multipart upload below `20MiB` and chunked `upload_sessions` (`Digest: sha=...` + `DELETE` abort) at/above `20MiB`, and polls `/2.0/events` `stream_position` in `Watcher`. OneDrive uses simple `PUT` below `4MiB` and `createUploadSession` (`5MiB` = `16 * 320KiB` default chunks, `PUT`/`DELETE` sent without `Authorization` to the pre-authenticated `uploadUrl`) at/above `4MiB`, and polls `/delta` `@odata.deltaLink` incrementally (with `410 Gone` resync).
- **Preset precedence:** passing `--preset` on the CLI resets preset-tuned `[transport]` sizing fields while preserving `.mudroom.toml` `header_probe_bytes`, `max_mbps`, `max_iops`, and `fast_copy` unless overridden by explicit CLI flags.

## Development

Upstream `libimg` crates are pinned by git revision in `Cargo.toml`. For local co-development against a sibling `../libimg` checkout, copy `.cargo/config.toml.example` to `.cargo/config.toml` (gitignored).

```bash
cargo fmt --all -- --check
cargo check -p mudroom-core --target wasm32-unknown-unknown
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

## Specifications

- [`specs/README.md`](specs/README.md) — Lifecycle-tracked Mudroom specifications index (`draft`, `review`, `active`, `landed`).
- [`specs/architecture.md`](specs/architecture.md) — End-to-end photo pipeline and catalog architecture (`landed`).
- [`specs/adapters.md`](specs/adapters.md) — Bidirectional catalog and sidecar adapter specification (`landed`).
- [`specs/people-search.md`](specs/people-search.md) — People naming, face regions, CRDT provenance, and background pipeline (`review`).
- [`specs/search-and-tags.md`](specs/search-and-tags.md) — Unified typed-tag model, query DSL, and pluggable index hooks (`review`).

## License

Licensed under the [Apache License, Version 2.0](LICENSE).
