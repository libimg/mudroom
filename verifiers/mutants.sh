#!/usr/bin/env bash
# Mutation testing harness wrapping `cargo-mutants` with hermetic scratch output,
# timeout protection, $GITHUB_STEP_SUMMARY Markdown table, and MUTANTS_MIN_KILL_PCT ratchet.
set -euo pipefail
export PYTHONDONTWRITEBYTECODE=1

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
ROOT="$(cd "${SCRIPT_DIR}/.." && pwd)"
# shellcheck source=_cargo_env.sh
source "${SCRIPT_DIR}/_cargo_env.sh"

MODE="scoped" # scoped | diff | full
DIFF_PATH=""
JOBS=""
TIMEOUT_SEC="${MUTANTS_TIMEOUT:-90}"
BUILD_TIMEOUT_SEC="${MUTANTS_BUILD_TIMEOUT:-120}"
MIN_TEST_TIMEOUT_SEC="${MUTANTS_MIN_TEST_TIMEOUT:-30}"
MIN_KILL_PCT="${MUTANTS_MIN_KILL_PCT:-0}"
STRICT_ZERO_MISSED=0
LIST_ONLY=0
JSON_OUT=0
OUT_PATH=""
SUMMARY_MD=""
TARGET_DIR=""
EXTRA_FILES=()
EXTRA_PKGS=()
EXTRA_MUTANT_ARGS=()

usage() {
  cat <<'EOF'
Usage: verifiers/mutants.sh [OPTIONS]

Mutation testing wrapper around `cargo-mutants` (hermetic temp --output dir):
  --scoped                 Mutate scoped core boundary slice (default).
  --in-diff <PATH>         Mutate only code touched in unified diff PATH.
  --full                   Mutate across the full workspace (bounded timeouts).
  -f, --file <GLOB>        Additional/override file glob filter (repeatable).
  -p, --package <PKG>      Additional/override package filter (repeatable).
  -F, --re <REGEX>         Regex filter for mutant names (repeatable).
  --shard <K/N>            Run only shard K of N (e.g. 1/4).
  -j, --jobs <N>           Parallel cargo-mutants jobs (default: min(4, nproc)).
  --timeout <SEC>          Per-mutant test timeout in seconds (default: 90).
  --build-timeout <SEC>    Per-mutant build timeout in seconds (default: 120).
  --min-kill-pct <PCT>     Fail if kill rate % < PCT (or set MUTANTS_MIN_KILL_PCT).
  --strict                 Fail if any viable mutant is missed or times out.
  --list                   List matching mutants only (do not execute).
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
    --scoped) MODE="scoped"; shift ;;
    --in-diff)
      [[ $# -lt 2 ]] && { echo "  ✗ --in-diff requires a diff file path" >&2; exit 2; }
      MODE="diff"; DIFF_PATH="$2"; shift 2
      ;;
    --full) MODE="full"; shift ;;
    -f|--file)
      [[ $# -lt 2 ]] && { echo "  ✗ $1 requires a glob argument" >&2; exit 2; }
      EXTRA_FILES+=("$2"); shift 2
      ;;
    -p|--package)
      [[ $# -lt 2 ]] && { echo "  ✗ $1 requires a package name" >&2; exit 2; }
      EXTRA_PKGS+=("$2"); shift 2
      ;;
    -F|--re)
      [[ $# -lt 2 ]] && { echo "  ✗ $1 requires a regex argument" >&2; exit 2; }
      EXTRA_MUTANT_ARGS+=(-F "$2"); shift 2
      ;;
    --shard)
      [[ $# -lt 2 ]] && { echo "  ✗ --shard requires K/N" >&2; exit 2; }
      EXTRA_MUTANT_ARGS+=(--shard "$2" --sharding round-robin); shift 2
      ;;
    -j|--jobs)
      [[ $# -lt 2 || ! "$2" =~ ^[1-9][0-9]*$ ]] && { echo "  ✗ $1 requires a positive integer" >&2; exit 2; }
      JOBS="$2"; shift 2
      ;;
    --timeout)
      [[ $# -lt 2 || ! "$2" =~ ^[1-9][0-9]*$ ]] && { echo "  ✗ --timeout requires a positive integer" >&2; exit 2; }
      TIMEOUT_SEC="$2"; shift 2
      ;;
    --build-timeout)
      [[ $# -lt 2 || ! "$2" =~ ^[1-9][0-9]*$ ]] && { echo "  ✗ --build-timeout requires a positive integer" >&2; exit 2; }
      BUILD_TIMEOUT_SEC="$2"; shift 2
      ;;
    --min-kill-pct)
      [[ $# -lt 2 ]] && { echo "  ✗ --min-kill-pct requires a number" >&2; exit 2; }
      MIN_KILL_PCT="$2"; shift 2
      ;;
    --strict) STRICT_ZERO_MISSED=1; shift ;;
    --list) LIST_ONLY=1; shift ;;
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

if ! command -v cargo-mutants >/dev/null 2>&1; then
  echo "  ✗ cargo-mutants not found on PATH (install with: cargo install cargo-mutants)" >&2
  exit 1
fi

if [[ -n "${TARGET_DIR}" ]]; then
  export CARGO_TARGET_DIR="${TARGET_DIR}"
else
  scope_cargo_target_dir "${ROOT}"
fi

if [[ -z "${JOBS}" ]]; then
  if command -v nproc >/dev/null 2>&1; then
    cpus="$(nproc)"
    JOBS=$(( cpus < 4 ? cpus : 4 ))
  else
    JOBS=2
  fi
fi

SCRATCH_DIR="$(mktemp -d "${TMPDIR:-/tmp}/mudroom_mutants.XXXXXX")"
trap 'rm -rf "${SCRATCH_DIR}"' EXIT

FILTER_ARGS=()
if [[ "${MODE}" == "diff" ]]; then
  if [[ ! -f "${DIFF_PATH}" ]]; then
    echo "  ✗ Diff file does not exist: ${DIFF_PATH}" >&2
    exit 2
  fi
  FILTER_ARGS+=(--in-diff "${DIFF_PATH}")
elif [[ "${MODE}" == "full" ]]; then
  FILTER_ARGS+=(--workspace --exclude "crates/mudroom-ui/**" --exclude "crates/mudroom-cli/src/ui.rs")
else
  if [[ "${#EXTRA_PKGS[@]}" -eq 0 && "${#EXTRA_FILES[@]}" -eq 0 ]]; then
    FILTER_ARGS+=(-p mudroom-core -f "crates/mudroom-core/src/transform.rs" -f "crates/mudroom-core/src/schema.rs")
  fi
fi

for p in ${EXTRA_PKGS[@]+"${EXTRA_PKGS[@]}"}; do
  FILTER_ARGS+=(-p "${p}")
done
for f in ${EXTRA_FILES[@]+"${EXTRA_FILES[@]}"}; do
  FILTER_ARGS+=(-f "${f}")
done
for a in ${EXTRA_MUTANT_ARGS[@]+"${EXTRA_MUTANT_ARGS[@]}"}; do
  FILTER_ARGS+=("${a}")
done

COMMON_ARGS=(
  --no-config
  --no-shuffle
  --colors never
  --annotations none
)
if [[ -f "${ROOT}/Cargo.lock" ]]; then
  COMMON_ARGS+=(-C --locked)
fi
if [[ "${CARGO_OFFLINE:-0}" == "1" ]]; then
  COMMON_ARGS+=(-C --offline)
fi

cd "${ROOT}"

LIST_JSON="${SCRATCH_DIR}/mutants_list.json"
cargo mutants "${COMMON_ARGS[@]}" "${FILTER_ARGS[@]}" --list --json > "${LIST_JSON}"

MUTANT_COUNT="$("${PYTHON3_BIN:-python3}" -c "import json,sys; print(len(json.load(open(sys.argv[1]))))" "${LIST_JSON}")"
echo "=== [Mutants] mode=${MODE}, matching mutants=${MUTANT_COUNT}, jobs=${JOBS} ==="

if [[ "${LIST_ONLY}" == "1" || "${MUTANT_COUNT}" == "0" ]]; then
  "${PYTHON3_BIN:-python3}" - "${MODE}" "${MUTANT_COUNT}" "${MIN_KILL_PCT}" "${LIST_ONLY}" "${JSON_OUT}" "${OUT_PATH}" "${SUMMARY_MD}" <<'PY'
import json, os, pathlib, sys

mode = sys.argv[1]
count = int(sys.argv[2])
min_pct = float(sys.argv[3])
list_only = sys.argv[4] == "1"
json_out = sys.argv[5] == "1"
out_path = sys.argv[6]
summary_md = sys.argv[7]

report = {
    "schema": "mudroom.mutants@v1",
    "mode": mode,
    "status": "listed" if list_only else "no_mutants",
    "total_mutants": count,
    "caught": 0,
    "missed": 0,
    "timeout": 0,
    "unviable": 0,
    "kill_pct": 100.0,
    "min_kill_pct": min_pct,
}
md = (
    f"### Mudroom Mutation Testing ({mode})\n\n"
    f"| Total | Caught | Missed | Timeout | Unviable | Kill % | Min % | Status |\n"
    f"|---:|---:|---:|---:|---:|---:|---:|---|\n"
    f"| {count} | 0 | 0 | 0 | 0 | 100.0% | {min_pct:.1f}% | {report['status']} |\n\n"
)
if out_path:
    p = pathlib.Path(out_path)
    p.parent.mkdir(parents=True, exist_ok=True)
    p.write_text(json.dumps(report, indent=2) + "\n", encoding="utf-8")
if summary_md:
    p = pathlib.Path(summary_md)
    p.parent.mkdir(parents=True, exist_ok=True)
    with p.open("a", encoding="utf-8") as fh:
        fh.write(md)
gh_summary = os.environ.get("GITHUB_STEP_SUMMARY", "").strip()
if gh_summary and gh_summary != summary_md:
    with open(gh_summary, "a", encoding="utf-8") as fh:
        fh.write(md)
if json_out:
    print(json.dumps(report, indent=2))
PY
  exit 0
fi

RUN_ARGS=(
  "${COMMON_ARGS[@]}"
  "${FILTER_ARGS[@]}"
  --output "${SCRATCH_DIR}"
  --jobs "${JOBS}"
  --timeout "${TIMEOUT_SEC}"
  --build-timeout "${BUILD_TIMEOUT_SEC}"
  --minimum-test-timeout "${MIN_TEST_TIMEOUT_SEC}"
  --test-workspace false
)

set +e
cargo mutants "${RUN_ARGS[@]}"
MUTANTS_RC=$?
set -e

OUTCOMES_JSON="${SCRATCH_DIR}/mutants.out/outcomes.json"
if [[ ! -f "${OUTCOMES_JSON}" ]]; then
  echo "  ✗ cargo-mutants did not emit ${OUTCOMES_JSON} (exit=${MUTANTS_RC})" >&2
  exit 1
fi

"${PYTHON3_BIN:-python3}" - "${OUTCOMES_JSON}" "${MODE}" "${MIN_KILL_PCT}" "${STRICT_ZERO_MISSED}" "${MUTANTS_RC}" "${JSON_OUT}" "${OUT_PATH}" "${SUMMARY_MD}" <<'PY'
import json, os, pathlib, sys

outcomes_path = pathlib.Path(sys.argv[1])
mode = sys.argv[2]
min_pct = float(sys.argv[3])
strict_zero = sys.argv[4] == "1"
mutants_rc = int(sys.argv[5])
json_out = sys.argv[6] == "1"
out_path = sys.argv[7]
summary_md = sys.argv[8]

raw = json.loads(outcomes_path.read_text(encoding="utf-8"))
outcomes = raw.get("outcomes", [])

caught = 0
missed = 0
timed_out = 0
unviable = 0
other = 0
missed_samples: list[str] = []

for entry in outcomes:
    summary = str(entry.get("summary", ""))
    scenario = entry.get("scenario", {})
    if scenario == "Baseline" or (isinstance(scenario, dict) and "Baseline" in scenario):
        if summary not in ("Success", "Baseline"):
            print(f"error: baseline test suite failed ({summary})", file=sys.stderr)
            sys.exit(1)
        continue
    if summary == "CaughtMutant":
        caught += 1
    elif summary == "MissedMutant":
        missed += 1
        if len(missed_samples) < 20:
            mut = (scenario.get("Mutant") or {}) if isinstance(scenario, dict) else {}
            fn = (mut.get("function") or {}).get("function_name") or ""
            file_p = mut.get("file") or ""
            span = ((mut.get("span") or {}).get("start") or {}).get("line", "")
            repl = mut.get("replacement") or ""
            missed_samples.append(f"{file_p}:{span} {fn} ({repl})".strip())
    elif summary == "Timeout":
        timed_out += 1
    elif summary == "Unviable":
        unviable += 1
    else:
        other += 1

denom = caught + missed + timed_out
kill_pct = (100.0 * caught / denom) if denom > 0 else 100.0
passed = (kill_pct + 1e-9 >= min_pct) and (not strict_zero or (missed == 0 and timed_out == 0))
if mutants_rc not in (0, 2, 3):
    passed = False

report = {
    "schema": "mudroom.mutants@v1",
    "mode": mode,
    "status": "passed" if passed else "failed",
    "cargo_mutants_exit": mutants_rc,
    "total_mutants": caught + missed + timed_out + unviable,
    "viable_mutants": denom,
    "caught": caught,
    "missed": missed,
    "timeout": timed_out,
    "unviable": unviable,
    "other": other,
    "kill_pct": round(kill_pct, 2),
    "min_kill_pct": min_pct,
    "missed_samples": missed_samples,
}

md_lines = [
    f"### Mudroom Mutation Testing ({mode})",
    "",
    "| Total | Caught | Missed | Timeout | Unviable | Kill % | Min % | Status |",
    "|---:|---:|---:|---:|---:|---:|---:|---|",
    f"| {report['total_mutants']} | {caught} | {missed} | {timed_out} | {unviable} | {kill_pct:.1f}% | {min_pct:.1f}% | {report['status']} |",
    "",
]
if missed_samples:
    md_lines.append("<details><summary>Sample missed mutants</summary>\n")
    for s in missed_samples[:10]:
        md_lines.append(f"- `{s}`")
    md_lines.append("\n</details>\n")
md_text = "\n".join(md_lines)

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
else:
    print(
        f"  [mutants] total={report['total_mutants']} caught={caught} missed={missed} "
        f"timeout={timed_out} unviable={unviable} kill={kill_pct:.1f}% (min={min_pct:.1f}%)"
    )

if not passed:
    print(
        f"  ✗ Mutation ratchet failed: kill_pct={kill_pct:.1f}% < min={min_pct:.1f}% "
        f"(missed={missed}, timeout={timed_out}, exit={mutants_rc})",
        file=sys.stderr,
    )
    sys.exit(1)
PY

echo "  ✓ Mutation testing passed"
