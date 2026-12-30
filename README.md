# Mudroom

Fast, local-first photo ingest, catalog sync, and GPU workbench built on [`libimg`](https://github.com/libimg/libimg).

Mudroom keeps pure image and catalog logic separate from streaming I/O and UI surfaces:

-   **Media I/O** — single-read `1 -> N` ingest, BLAKE3 verification, quiescence
    watching, and 11 backends (`file`, HTTP, S3/GCS/Azure/Drive/Dropbox/Box/OneDrive, SFTP/SMB).
-   **Catalog & Search** — HLC/CRDT event log, lossless `.xmp` sidecars,
    6-ecosystem adapters, and typed-tag search across SQLite and Postgres.
-   **GPU & Agent Workbench** — native `wgpu` desktop window, installable
    `wasm32` PWA (`--web`), and `--json` / `--agent` automation across every command.

## Getting started

**Release (default)** — downloads the latest SHA-256-verified prebuilt binary
and writes `install.json` to track GitHub Releases:

```sh
curl -fsSL https://suo.is/mud | sh
```

**HEAD (from source)** — keeps a persistent `git` clone of `main` in
`~/.local/share/mudroom/src` (override with `--src-dir`), installs missing Rust
`>= 1.95` via `rustup`, builds from source, and tracks `origin/main`:

```sh
curl -fsSL https://suo.is/mud | sh -s -- --head
```

Re-running either command is safe and idempotent: it preserves your config and
catalog data, updates `install.json`, and lets you switch between `--release`
and `--head` (or run `mud upgrade` anytime).

## CLI commands

### Workflow

-   `mud io` — plan, copy (`cp`), move (`mv`), watch, probe (`preview-remote`),
    inspect (`status`), and benchmark (`bench`) media transport I/O.
-   `mud catalog` — inspect, init, convert, merge, verify, search, tag,
    checkout, and sync catalogs across Lightroom, Capture One, darktable,
    digiKam, Photo Mechanic, Apple Photos, XMP, and Canonical.
-   `mud ui` — launch the native `wgpu` desktop workbench or `--web` HTTP/SSE
    PWA server.

### Maintenance

-   `mud doctor` — validate `.mudroom.toml` config, audit env-var bindings, and
    probe endpoints read-only.
-   `mud upgrade` — update `mud` from GitHub Releases or source `HEAD`, inspect
    status (`--status`), or roll back (`--rollback`).

### Examples

```sh
# Preview destination paths, then copy 1-to-N with a durable journal
mud io plan file:///path/to/card file:///path/to/archive --template "{yyyy}/{mm}/{stem}.{ext_lower}"
mud io copy file:///path/to/card file:///path/to/nvme file:///path/to/backup --db ./mudroom.db
mud io watch file:///path/to/drop file:///path/to/archive --quiescence-ms 500

# Convert and search catalogs across ecosystems
mud catalog inspect ./shoot.lrcat --ignore-locks
mud catalog convert ./shoot.lrcat ./out --to capture-one --dry-run
mud catalog search "rating:>=4 flag:pick" --catalog ./checkout

# Launch the GPU workbench or web PWA, validate config, and self-update
mud ui --catalog ./checkout
mud ui --web --open
mud doctor --json
mud upgrade --check
mud upgrade --release
mud upgrade --head
```

Global options: `--json`, `--agent`, and `--help` (pass `--config <PATH>` or
`--no-config` on workflow/doctor commands). Run `mud <command> --help` for all
flags and subcommands.

## Specifications & verification

-   [`specs/README.md`](specs/README.md) — living architecture, catalog
    adapter, search, edit, and UI platform specifications.
-   [`verifiers/README.md`](verifiers/README.md) — Stage 0–2 verification
    ladder and [`specs/feature-map.toml`](specs/feature-map.toml) parity checks.
-   Licensed under the [Apache License, Version 2.0](LICENSE).
