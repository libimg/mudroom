#!/usr/bin/env bash
# Deterministic fuzz corpus replay, target verification, and optional bounded libFuzzer runner.
set -euo pipefail
export PYTHONDONTWRITEBYTECODE=1

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
ROOT="$(cd "${SCRIPT_DIR}/.." && pwd)"
# shellcheck source=_cargo_env.sh
source "${SCRIPT_DIR}/_cargo_env.sh"

RUN_CHECK=0
RUN_LIBFUZZER=0
RUN_LIBFUZZER_IF_AVAILABLE=0
FUZZ_SECONDS=15
JSON_OUT=0
OUT_PATH=""
SUMMARY_MD=""
TARGET_DIR=""

usage() {
  cat <<'EOF'
Usage: verifiers/fuzz.sh [OPTIONS]

Deterministic fuzz corpus replay and boundary verification for Mudroom (`fuzz/`):
  --replay                 Replay all checked-in seed corpora on stable Rust (default).
  --check                  Run --replay + verify non-empty corpora, `cargo check --bins`,
                           and `cargo clippy --lib -- -D warnings` on `fuzz/`.
  --run                    Also run bounded `cargo fuzz run` across all 5 targets
                           (requires `cargo-fuzz` and a nightly toolchain).
  --run-if-available       Run bounded `cargo fuzz run` only if `cargo-fuzz` + nightly exist.
  --seconds <N>            Seconds per target for `--run` (default: 15).
  --json                   Emit JSON report to stdout.
  --out <PATH>             Write JSON report to PATH.
  --summary-md <PATH>      Write Markdown summary table to PATH (also appends to
                           $GITHUB_STEP_SUMMARY when set).
  --target-dir <DIR>       Optional CARGO_TARGET_DIR override.
  -h, --help               Show this help message.
EOF
}

while [[ $# -gt 0 ]]; do
  case "$1" in
    --replay) shift ;;
    --check) RUN_CHECK=1; shift ;;
    --run) RUN_LIBFUZZER=1; shift ;;
    --run-if-available) RUN_LIBFUZZER_IF_AVAILABLE=1; shift ;;
    --seconds)
      if [[ $# -lt 2 || ! "$2" =~ ^[1-9][0-9]*$ ]]; then
        echo "  ✗ --seconds requires a positive integer" >&2
        exit 2
      fi
      FUZZ_SECONDS="$2"
      shift 2
      ;;
    --json) JSON_OUT=1; shift ;;
    --out)
      [[ $# -lt 2 ]] && { echo "  ✗ --out requires a path" >&2; exit 2; }
      OUT_PATH="$2"; shift 2
      ;;
    --summary-md)
      [[ $# -lt 2 ]] && { echo "  ✗ --summary-md requires a path" >&2; exit 2; }
      SUMMARY_MD="$2"; shift 2
      ;;
    --target-dir)
      [[ $# -lt 2 ]] && { echo "  ✗ --target-dir requires a path" >&2; exit 2; }
      TARGET_DIR="$2"; shift 2
      ;;
    -h|--help) usage; exit 0 ;;
    *)
      echo "  ✗ Unknown option: $1" >&2
      usage >&2
      exit 2
      ;;
  esac
done

if [[ -n "${TARGET_DIR}" ]]; then
  export CARGO_TARGET_DIR="${TARGET_DIR}"
else
  scope_cargo_target_dir "${ROOT}"
fi

OFFLINE_FLAG=()
if [[ "${CARGO_OFFLINE:-0}" == "1" ]]; then
  OFFLINE_FLAG=(--offline)
fi
LOCK_FLAG=()
if [[ -f "${ROOT}/fuzz/Cargo.lock" ]]; then
  LOCK_FLAG=(--locked)
fi

TARGETS=(
  "fuzz_search_dsl"
  "fuzz_template_and_endpoint"
  "fuzz_xmp_sidecar"
  "fuzz_lrlibrary_and_lua"
  "fuzz_crdt_and_http"
)

echo "=== [Fuzz] Verifying seed corpora and running deterministic replay ==="
TOTAL_SEEDS=0
TARGET_COUNTS=()
for t in "${TARGETS[@]}"; do
  cdir="${ROOT}/fuzz/corpus/${t}"
  if [[ ! -d "${cdir}" ]]; then
    echo "  ✗ Missing corpus directory: ${cdir}" >&2
    exit 1
  fi
  cnt="$(find "${cdir}" -maxdepth 1 -type f | wc -l | tr -d ' ')"
  if [[ "${cnt}" -eq 0 ]]; then
    echo "  ✗ Empty seed corpus for ${t}" >&2
    exit 1
  fi
  TOTAL_SEEDS=$((TOTAL_SEEDS + cnt))
  TARGET_COUNTS+=("${t}:${cnt}")
  echo "  [corpus] ${t}: ${cnt} seed(s)"
done

cd "${ROOT}"
cargo test ${OFFLINE_FLAG[@]+"${OFFLINE_FLAG[@]}"} ${LOCK_FLAG[@]+"${LOCK_FLAG[@]}"} \
  --manifest-path "${ROOT}/fuzz/Cargo.toml" --lib

if [[ "${RUN_CHECK}" == "1" ]]; then
  echo "=== [Fuzz] Checking fuzz target binaries and clippy hygiene ==="
  cargo check ${OFFLINE_FLAG[@]+"${OFFLINE_FLAG[@]}"} ${LOCK_FLAG[@]+"${LOCK_FLAG[@]}"} \
    --manifest-path "${ROOT}/fuzz/Cargo.toml" --bins
  cargo clippy ${OFFLINE_FLAG[@]+"${OFFLINE_FLAG[@]}"} ${LOCK_FLAG[@]+"${LOCK_FLAG[@]}"} \
    --manifest-path "${ROOT}/fuzz/Cargo.toml" --lib -- -D warnings
fi

LIBFUZZER_STATUS="skipped"
if [[ "${RUN_LIBFUZZER}" == "1" || "${RUN_LIBFUZZER_IF_AVAILABLE}" == "1" ]]; then
  HAS_CARGO_FUZZ=0
  HAS_NIGHTLY=0
  command -v cargo-fuzz >/dev/null 2>&1 && HAS_CARGO_FUZZ=1
  if command -v rustup >/dev/null 2>&1 && rustup toolchain list 2>/dev/null | grep -q "nightly"; then
    HAS_NIGHTLY=1
  fi
  if [[ "${HAS_CARGO_FUZZ}" == "1" && "${HAS_NIGHTLY}" == "1" ]]; then
    echo "=== [Fuzz] Running bounded libFuzzer (${FUZZ_SECONDS}s/target) ==="
    SCRATCH_CORPUS="$(mktemp -d "${TMPDIR:-/tmp}/mudroom_fuzz_artifacts.XXXXXX")"
    trap 'rm -rf "${SCRATCH_CORPUS}"' EXIT
    for t in "${TARGETS[@]}"; do
      echo "  [libfuzzer] ${t} (${FUZZ_SECONDS}s)"
      mkdir -p "${SCRATCH_CORPUS}/corpus_${t}"
      RUSTUP_TOOLCHAIN=nightly cargo fuzz run --fuzz-dir "${ROOT}/fuzz" "${t}" \
        "${SCRATCH_CORPUS}/corpus_${t}" "${ROOT}/fuzz/corpus/${t}" \
        -- -max_total_time="${FUZZ_SECONDS}" -artifact_prefix="${SCRATCH_CORPUS}/"
    done
    LIBFUZZER_STATUS="passed"
  elif [[ "${RUN_LIBFUZZER}" == "1" ]]; then
    echo "  ✗ --run requested but cargo-fuzz (${HAS_CARGO_FUZZ}) or nightly toolchain (${HAS_NIGHTLY}) is missing" >&2
    exit 1
  else
    echo "  [libfuzzer] cargo-fuzz or nightly unavailable; skipping active libFuzzer run"
  fi
fi

"${PYTHON3_BIN:-python3}" - "${TOTAL_SEEDS}" "${LIBFUZZER_STATUS}" "${RUN_CHECK}" "${JSON_OUT}" "${OUT_PATH}" "${SUMMARY_MD}" "${TARGET_COUNTS[@]}" <<'PY'
import json, os, pathlib, sys

total_seeds = int(sys.argv[1])
libfuzzer_status = sys.argv[2]
run_check = sys.argv[3] == "1"
json_out = sys.argv[4] == "1"
out_path = sys.argv[5]
summary_md = sys.argv[6]
pairs = [p.split(":", 1) for p in sys.argv[7:]]

report = {
    "schema": "mudroom.fuzz@v1",
    "targets": {k: {"seeds": int(v), "replay": "passed"} for k, v in pairs},
    "total_targets": len(pairs),
    "total_seeds": total_seeds,
    "bins_checked": run_check,
    "libfuzzer_status": libfuzzer_status,
}

md_lines = [
    "### Mudroom Fuzz Corpus & Boundary Report",
    "",
    "| Target | Seeds | Corpus Replay |",
    "|---|---:|---|",
]
for k, v in pairs:
    md_lines.append(f"| `{k}` | {v} | passed |")
md_lines.append("")
md_lines.append(f"**Total:** {len(pairs)} targets, {total_seeds} seeds replayed (`libfuzzer`: {libfuzzer_status})")
md_text = "\n".join(md_lines) + "\n"

if out_path:
    p = pathlib.Path(out_path)
    p.parent.mkdir(parents=True, exist_ok=True)
    p.write_text(json.dumps(report, indent=2) + "\n", encoding="utf-8")

if summary_md:
    p = pathlib.Path(summary_md)
    p.parent.mkdir(parents=True, exist_ok=True)
    with p.open("a", encoding="utf-8") as fh:
        fh.write(md_text)

gh_summary = os.environ.get("GITHUB_STEP_SUMMARY", "").strip()
if gh_summary and gh_summary != summary_md:
    with open(gh_summary, "a", encoding="utf-8") as fh:
        fh.write(md_text)

if json_out:
    print(json.dumps(report, indent=2))
PY

echo "  ✓ Fuzz verification passed (${#TARGETS[@]} targets, ${TOTAL_SEEDS} seeds)"
