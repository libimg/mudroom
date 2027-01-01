# Mudroom Verifiers (`verifiers/`) & Feature Map

Portable, deterministic Stage 0–2 verification ladder and canonical feature-map
enforcement for Mudroom.

## Canonical Feature Map (`specs/feature-map.toml`)

[`specs/feature-map.toml`](../specs/feature-map.toml) (`schema_version = 1`) is
the single machine-readable inventory of every Mudroom capability across:

- `crates/mudroom-core`: zero-I/O domain URIs, `RelPath` traversal jail,
  `PathTransform`, and `MudroomConfig` presets.
- `crates/mudroom-io`: `TransportEngine`, `Watcher`, `SeenStore`,
  `bench`, and all 11 transport backends (`file://`, `http(s)://`, `s3://`,
  `gs://`, `az://`, `gdrive://`, `dropbox://`, `box://`, `onedrive://`,
  `sftp://`, `smb://`).
- `crates/mudroom-cli`: config discovery and all `Cmd` subcommands (`io`
  [`plan`, `copy`/`cp`, `move`/`mv`, `watch`, `preview-remote`, `status`,
  `bench`], `catalog`, `ui`, `doctor`, `upgrade`) via the `mud` binary.
- `crates/mudroom-catalog`: distributed CRDT catalog model, HLC/NDJSON event log,
  lossless `.xmp` sidecar codec, and adapter/fidelity contract.
- Web UI (`web/`, `crates/mudroom-ui-core`) and GitHub Actions
  workflows (`.github/workflows/ci.yml`, `.github/workflows/bench.yml`,
  `.github/workflows/release.yml`), plus `install.sh` (`verifiers/test_install.sh`).

Every feature records `id`, `title`, `surface`, `category`, `tier`, `status`,
`priority`, `paths`, `owner_ref`, and 3-layer test coverage (`l1_unit`, `l2_ui`,
`l3_e2e`).

## Discovery & Commands

When running the `verify` CLI inside Mudroom, it discovers `./verifiers/`
automatically via `verifiers/compile.sh`:

```bash
verify path            # resolves to <repo>/verifiers
verify doctor          # Stage 0: feature-map parity, boundaries, hygiene, wasm32
verify compile         # Stage 1: cargo fmt --check, wasm32 check, cargo clippy -D warnings
verify test            # Stage 2: verifier self-tests + cargo test --workspace
verify final           # uninterrupted Stage 0 -> Stage 2 sweep
```

Or invoke scripts directly from any directory:

```bash
bash verifiers/doctor.sh --strict
bash verifiers/compile.sh
bash verifiers/test.sh --fast
bash verifiers/fuzz.sh --check
bash verifiers/coverage.sh
bash verifiers/mutants.sh --list
```

## Coverage, Fuzz, Mutation & Property/Variant Suites

- **`verifiers/coverage.sh`**: Measures and ratchets all three Mudroom layers:
  1. **Library crates** (`crates/mudroom-core`, `crates/mudroom-io`, `crates/mudroom-catalog`, `crates/mudroom-ui-core`) via `cargo-llvm-cov` (or native `-C instrument-coverage` + `llvm-profdata`/`llvm-cov`),
  2. **CLI** (`crates/mudroom-cli` line coverage + `mud --help` subcommand tree introspection), and
  3. **UI** (`crates/mudroom-ui-core` + Chrome CDP V8 JS & CSS coverage via `Profiler.takePreciseCoverage` and `CSS.startRuleUsageTracking`, plus optional `test_ui_e2e.sh` integration when present).
  Enforces `COVERAGE_MIN_LINE_PCT`, `COVERAGE_MIN_LIB_PCT`, `COVERAGE_MIN_CLI_PCT`, `COVERAGE_MIN_UI_PCT`, `COVERAGE_MIN_CLI_SURFACE_PCT`, `COVERAGE_MIN_V8_JS_PCT`, and `COVERAGE_MIN_CSS_PCT`, and emits JSON + `$GITHUB_STEP_SUMMARY` tables.
- **`verifiers/fuzz.sh` & `fuzz/`**: Standalone fuzz crate (`exclude = ["fuzz"]` in `Cargo.toml`) covering untrusted parser boundaries (`fuzz_search_dsl`, `fuzz_template_and_endpoint`, `fuzz_xmp_sidecar`, `fuzz_lrlibrary_and_lua`, `fuzz_crdt_and_http`) with checked-in seed corpora, deterministic stable-Rust corpus replay (`--replay` / `--check`), and optional bounded libFuzzer runs (`--run`).
- **`verifiers/mutants.sh`**: Hermetic `cargo-mutants` wrapper supporting `--scoped`, `--in-diff <PATH>`, `--full`, `--shard <K/N>`, timeout protection, `$GITHUB_STEP_SUMMARY` tables, and `MUTANTS_MIN_KILL_PCT` ratchet.
- **Property & Variant Suites (`proptest`)**: `crates/mudroom-core/tests/proptest_core.rs`, `crates/mudroom-catalog/tests/proptest_crdt_edit.rs`, and `crates/mudroom-io/tests/proptest_io.rs` verifying `SEARCH_DSL`, `PathTransform`/`RelPath`, `EndpointUri`, `CaptureFingerprint`, CRDT algebraic laws (commutativity, associativity, idempotency, `WrongPerson` lock, publish/retract, `BatchId`/`undo_batch`), `CheckoutSlice` split-mutate-merge invariance, `EditDelta`/multi-variant isolation, and `TransportEngine`+`SeenStore` invariants.
- **CI Gates (`.github/workflows/ci.yml`)**: Runs `fmt`, `check`, `test`, `coverage`, `fuzz-and-variants`, and `mutants` directly in GitHub Actions.

## Stage 0 Invariants (`verifiers/doctor.sh --strict`)

1. **Feature Map schema & forward-coverage parity:** Validates
   `specs/feature-map.toml` (`schema_version = 1`), enforces path and test-layer
   existence for `implemented` entries, and fails if any workspace member in
   `Cargo.toml`, any source module under `crates/*/src/`, any `Cmd` subcommand
   in `crates/mudroom-cli/src/main.rs`, or any `.github/workflows/*.yml` file is
   unmapped.
2. **`mudroom-core` zero-I/O purity:** Bans `std::{fs,net,io,thread,process,env}`,
   `SystemTime::now`, `Instant::now`, and I/O crates in
   `crates/mudroom-core`, and verifies `wasm32-unknown-unknown` compilation.
3. **Unsafe & placeholder bans:** Enforces `[workspace.lints.rust] unsafe_code = "forbid"`,
   crate lint inheritance / `#![forbid(unsafe_code)]`, and zero `unsafe`,
   `#[allow(dead_code)]`, `#[allow(clippy::...)]`, `unimplemented!()`, `todo!()`,
   or argv secrets in production `src/`.
4. **Zero duplicate `#[test]` names:** Fails if the same `#[test]` function name
   appears in more than one `.rs` file.
5. **Comment hygiene & OSS purity:** Rejects bare `TODO`/`FIXME`/`HACK`/`XXX`
   without a tracked reference in non-doc comments, and guards against internal
   references in OSS files.
6. **Documentation link & path integrity:** Verifies `README.md`, `docs/SPEC.md`,
   `docs/ADAPTERS.md`, `specs/README.md`, `specs/architecture.md`,
   `specs/adapters.md`, `verifiers/README.md`, and `specs/feature-map.toml`
   exist, are non-empty, and contain no broken relative Markdown links or dead
   paths.
7. **Specs lifecycle & index parity (`specs-index-sync`):** Enforces that
   every `specs/*.md` (other than `specs/README.md`) uses lowercase kebab-case
   `<slug>.md`, starts with valid single-line YAML frontmatter (`title`,
   `status`, `summary`, `updated`) where `status` is one of `draft`, `review`,
   `active`, or `landed`, and has an exact 1:1 synchronized row under the
   matching `### <status>` index table in `specs/README.md`.

## Environment Overrides

- `CARGO_HOME` / `CARGO_TARGET_DIR`: Respected as-is when set. When
  `CARGO_TARGET_DIR` is unset and Cargo configures an external shared
  `build.target-dir`, `_cargo_env.sh` isolates builds into a per-toolchain pool
  (`pool-<major.minor>-<slot>`) and enables `sccache` when available.
- `MUDROOM_CHANGED_FILES`: Optional comma/newline list of modified repo paths for
  `--changed-only` / `--fast`.
- `CARGO_OFFLINE=1`: Passes `--offline` to `cargo` commands.
- `REQUIRE_WASM32=1`: Fails Stage 0/1 if `wasm32-unknown-unknown` is missing.
