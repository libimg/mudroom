#!/usr/bin/env bash
# Stage 2: Automated Mudroom workspace tests, verifier self-tests, and CLI contracts
set -euo pipefail
export PYTHONDONTWRITEBYTECODE=1

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
ROOT="$(cd "${SCRIPT_DIR}/.." && pwd)"
# shellcheck source=_cargo_env.sh
source "${SCRIPT_DIR}/_cargo_env.sh"

scope_cargo_target_dir "${ROOT}"

if [[ ! -f "${ROOT}/Cargo.toml" ]]; then
  echo "  ✗ Workspace Cargo.toml not found at ${ROOT}" >&2
  exit 1
fi

FAST=0
CHANGED_FILES_ARG=""
POSITIONAL=()

usage() {
  cat <<'EOF'
Usage: verifiers/test.sh [--fast] [--changed-file <PATH> | --files <LIST>] [TARGET]

Stage 2 automated test runner:
  (default)             Run verifier self-tests (`verifiers/test_verifiers.py`) and full
                        `cargo test --locked --workspace --no-fail-fast`.
  --fast                Inner-loop mode: skip unrelated crates based on changed files; for
                        docs/specs/verifiers-only diffs, run `doctor.sh --strict` + `test_verifiers.py`.
  --changed-file <PATH> Provide changed file(s) explicitly (repeatable).
  --files <LIST>        Comma/semicolon/newline-separated changed paths.
  TARGET                Optional crate name, crate subdir, `.rs` test file, or test filter.
EOF
}

while [[ $# -gt 0 ]]; do
  case "$1" in
    --fast)
      FAST=1
      shift
      ;;
    --changed-file|--files)
      if [[ $# -lt 2 ]]; then
        echo "  ✗ $1 requires a path argument" >&2
        exit 2
      fi
      if [[ -n "${CHANGED_FILES_ARG}" ]]; then
        CHANGED_FILES_ARG+=$'\n'"$2"
      else
        CHANGED_FILES_ARG="$2"
      fi
      shift 2
      ;;
    -h|--help)
      usage
      exit 0
      ;;
    -*)
      echo "  ✗ Unknown option: $1" >&2
      usage >&2
      exit 2
      ;;
    *)
      POSITIONAL+=("$1")
      shift
      ;;
  esac
done

OFFLINE_FLAG=()
if [[ "${CARGO_OFFLINE:-0}" == "1" ]]; then
  OFFLINE_FLAG=(--offline)
fi
LOCK_FLAG=()
if [[ -f "${ROOT}/Cargo.lock" ]]; then
  LOCK_FLAG=(--locked)
fi

TMP_BASE="${MUDROOM_TMP_ROOT:-${TEST_TMPDIR:-${TMPDIR:-/tmp}}}"
mkdir -p "${TMP_BASE}"
XDG_STATE_HOME="$(mktemp -d "${TMP_BASE}/mudroom_test_xdg.XXXXXX")"
export XDG_STATE_HOME
trap 'rm -rf "${XDG_STATE_HOME}"' EXIT

collect_changed_files() {
  if [[ -n "${CHANGED_FILES_ARG}" ]]; then
    printf '%s\n' "${CHANGED_FILES_ARG}" | tr ',;' '\n\n' | sed -e 's|^[[:space:]]*||' -e 's|[[:space:]]*$||' -e 's|^\./||' -e '/^$/d' | LC_ALL=C sort -u
    return 0
  fi
  if [[ -n "${MUDROOM_CHANGED_FILES:-}" ]]; then
    printf '%s\n' "${MUDROOM_CHANGED_FILES}" | tr ',;' '\n\n' | sed -e 's|^[[:space:]]*||' -e 's|[[:space:]]*$||' -e 's|^\./||' -e '/^$/d' | LC_ALL=C sort -u
    return 0
  fi
  if [[ -e "${ROOT}/.git" ]] && command -v git >/dev/null 2>&1; then
    local git_diff="" git_cached="" git_untracked=""
    git_diff="$(git -C "${ROOT}" diff --no-renames --name-only HEAD 2>/dev/null || true)"
    git_cached="$(git -C "${ROOT}" diff --no-renames --cached --name-only 2>/dev/null || true)"
    git_untracked="$(git -C "${ROOT}" ls-files --others --exclude-standard 2>/dev/null || true)"
    {
      printf '%s\n' "${git_diff}"
      printf '%s\n' "${git_cached}"
      printf '%s\n' "${git_untracked}"
    } | sed -e 's|^\./||' -e '/^[[:space:]]*$/d' | LC_ALL=C sort -u
    return 0
  fi
}

map_changed_files() {
  local changed_list="$1"
  "${PYTHON3_BIN:-python3}" - "${ROOT}" "${changed_list}" <<'PY'
import pathlib, re, sys

try:
    import tomllib
except ImportError:
    tomllib = None

root = pathlib.Path(sys.argv[1]).resolve()
files = [l.strip().removeprefix("./") for l in sys.argv[2].splitlines() if l.strip()]

def read_pkg_name(toml_path: pathlib.Path) -> str:
    text = toml_path.read_text(encoding="utf-8", errors="ignore")
    if tomllib is not None:
        try:
            pkg = tomllib.loads(text).get("package", {})
            if isinstance(pkg, dict) and pkg.get("name"):
                return str(pkg["name"])
        except Exception:
            pass
    m = re.search(r'(?ms)^\[package\]\s.*?^name\s*=\s*"([^"]+)"', text)
    return m.group(1) if m else ""

has_rust = False
root_manifest = False
has_verifiers = False
pkgs: list[str] = []
seen: set[str] = set()

for rel in files:
    if rel in ("Cargo.toml", "Cargo.lock") or rel == "crates/mudroom-core" or rel.startswith("crates/mudroom-core/"):
        has_rust = True
        root_manifest = True
        continue
    if rel == "install.sh" or rel.startswith(("verifiers/", "specs/", ".github/")):
        has_verifiers = True
    if rel.endswith((".rs", ".toml", ".lock")) and rel.startswith("crates/"):
        has_rust = True
    p = root / rel
    cur = p if p.is_dir() else p.parent
    while True:
        toml_path = cur / "Cargo.toml"
        if toml_path.is_file() and cur != root:
            name = read_pkg_name(toml_path)
            if name:
                if name not in seen:
                    seen.add(name)
                    pkgs.append(name)
                break
        if cur == root or cur.parent == cur:
            break
        cur = cur.parent

print(f"{1 if has_rust else 0}|{1 if root_manifest else 0}|{1 if has_verifiers else 0}|{' '.join(pkgs)}")
PY
}

resolve_target() {
  "${PYTHON3_BIN:-python3}" - "${ROOT}" "$1" <<'PY'
import pathlib, re, sys

try:
    import tomllib
except ImportError:
    tomllib = None

root = pathlib.Path(sys.argv[1]).resolve()
raw = sys.argv[2]
p = pathlib.Path(raw)
if not p.is_absolute():
    p = root / p

if p.exists():
    cur = p if p.is_dir() else p.parent
    while True:
        toml_path = cur / "Cargo.toml"
        if toml_path.is_file() and cur != root:
            text = toml_path.read_text(encoding="utf-8", errors="ignore")
            pkg_name = ""
            if tomllib is not None:
                try:
                    pkg_name = str(tomllib.loads(text).get("package", {}).get("name", ""))
                except Exception:
                    pass
            if not pkg_name:
                m = re.search(r'(?ms)^\[package\]\s.*?^name\s*=\s*"([^"]+)"', text)
                pkg_name = m.group(1) if m else ""
            test_target = ""
            if p.is_file() and p.suffix == ".rs":
                rel = p.relative_to(cur).as_posix()
                if rel.startswith("tests/") and "/" not in rel[len("tests/"):]:
                    test_target = p.stem
            print(f"pkg|{pkg_name}|{test_target}")
            sys.exit(0)
        if cur == root or cur.parent == cur:
            break
        cur = cur.parent

print(f"raw|{raw}|")
PY
}

run_verifier_self_tests() {
  if [[ -f "${SCRIPT_DIR}/test_verifiers.py" ]]; then
    "${PYTHON3_BIN:-python3}" "${SCRIPT_DIR}/test_verifiers.py"
  fi
}

run_test_pkg() {
  local pkg="$1"
  local test_bin="${2:-}"
  local feat_args=()
  if [[ "${pkg}" == "mudroom-desktop" ]] && ! desktop_sys_deps_available; then
    if [[ "${REQUIRE_DESKTOP:-0}" == "1" || "${CI:-}" == "true" ]]; then
      echo "  ✗ Linux desktop WebKitGTK deps (webkit2gtk-4.1, gtk+-3.0) not found (required in CI / REQUIRE_DESKTOP=1)" >&2
      exit 1
    fi
    echo "  ⚠ webkit2gtk-4.1 / gtk+-3.0 dev headers absent; testing mudroom-desktop with --no-default-features"
    feat_args=(--no-default-features)
  fi
  if [[ -n "${test_bin}" ]]; then
    echo "  [test] Running cargo test -p ${pkg} ${feat_args[*]:-} --test ${test_bin}"
    cargo test ${OFFLINE_FLAG[@]+"${OFFLINE_FLAG[@]}"} ${LOCK_FLAG[@]+"${LOCK_FLAG[@]}"} -p "${pkg}" ${feat_args[@]+"${feat_args[@]}"} --test "${test_bin}" --no-fail-fast
  else
    echo "  [test] Running cargo test -p ${pkg} ${feat_args[*]:-}"
    cargo test ${OFFLINE_FLAG[@]+"${OFFLINE_FLAG[@]}"} ${LOCK_FLAG[@]+"${LOCK_FLAG[@]}"} -p "${pkg}" ${feat_args[@]+"${feat_args[@]}"} --no-fail-fast
  fi
}

run_test_workspace() {
  if desktop_sys_deps_available; then
    cargo test ${OFFLINE_FLAG[@]+"${OFFLINE_FLAG[@]}"} ${LOCK_FLAG[@]+"${LOCK_FLAG[@]}"} --workspace --no-fail-fast
  elif [[ "${REQUIRE_DESKTOP:-0}" == "1" || "${CI:-}" == "true" ]]; then
    echo "  ✗ Linux desktop WebKitGTK deps (webkit2gtk-4.1, gtk+-3.0) not found (required in CI / REQUIRE_DESKTOP=1)" >&2
    exit 1
  else
    echo "  ⚠ webkit2gtk-4.1 / gtk+-3.0 dev headers absent; testing workspace excluding mudroom-desktop native-webview"
    cargo test ${OFFLINE_FLAG[@]+"${OFFLINE_FLAG[@]}"} ${LOCK_FLAG[@]+"${LOCK_FLAG[@]}"} --workspace --exclude mudroom-desktop --no-fail-fast
    cargo test ${OFFLINE_FLAG[@]+"${OFFLINE_FLAG[@]}"} ${LOCK_FLAG[@]+"${LOCK_FLAG[@]}"} -p mudroom-desktop --no-default-features --no-fail-fast
  fi
}

echo "=== [Stage 2: Test] XDG_STATE_HOME isolated to ${XDG_STATE_HOME} ==="

if [[ "${#POSITIONAL[@]}" -gt 0 ]]; then
  TARGET="${POSITIONAL[0]}"
  if [[ "${TARGET}" == "verifiers" || "${TARGET}" == "verifiers/" || "${TARGET}" == "verifiers/test_verifiers.py" ]]; then
    run_verifier_self_tests
    echo "  ✓ Stage 2 targeted verifier tests passed"
    exit 0
  fi
  if [[ "${TARGET}" == "verifiers/test_install.sh" || "${TARGET}" == "test_install.sh" ]]; then
    bash "${SCRIPT_DIR}/test_install.sh"
    echo "  ✓ Stage 2 targeted installer tests passed"
    exit 0
  fi
  if [[ "${TARGET}" == "fuzz" || "${TARGET}" == "fuzz/" || "${TARGET}" == "verifiers/fuzz.sh" ]]; then
    bash "${SCRIPT_DIR}/fuzz.sh" --replay
    echo "  ✓ Stage 2 targeted fuzz replay passed"
    exit 0
  fi
  RESOLVED="$(resolve_target "${TARGET}")"
  IFS='|' read -r KIND PKG TEST_BIN <<< "${RESOLVED}"
  cd "${ROOT}"
  if [[ "${KIND}" == "pkg" && -n "${PKG}" ]]; then
    run_test_pkg "${PKG}" "${TEST_BIN}"
  elif cargo metadata --no-deps --format-version 1 2>/dev/null | "${PYTHON3_BIN:-python3}" -c "import json,sys; names={p['name'] for p in json.load(sys.stdin)['packages']}; sys.exit(0 if sys.argv[1] in names else 1)" "${TARGET}"; then
    run_test_pkg "${TARGET}"
  else
    echo "  [test] Running cargo test --workspace -- ${TARGET}"
    if desktop_sys_deps_available; then
      cargo test ${OFFLINE_FLAG[@]+"${OFFLINE_FLAG[@]}"} ${LOCK_FLAG[@]+"${LOCK_FLAG[@]}"} --workspace -- "${TARGET}"
    else
      cargo test ${OFFLINE_FLAG[@]+"${OFFLINE_FLAG[@]}"} ${LOCK_FLAG[@]+"${LOCK_FLAG[@]}"} --workspace --exclude mudroom-desktop -- "${TARGET}"
      cargo test ${OFFLINE_FLAG[@]+"${OFFLINE_FLAG[@]}"} ${LOCK_FLAG[@]+"${LOCK_FLAG[@]}"} -p mudroom-desktop --no-default-features -- "${TARGET}"
    fi
  fi
  echo "  ✓ Stage 2 targeted test passed"
  exit 0
fi

if [[ "${FAST}" == "1" ]]; then
  CHANGED_LIST="$(collect_changed_files || true)"
  IFS='|' read -r HAS_RUST ROOT_MANIFEST HAS_VERIFIERS PKGS <<< "$(map_changed_files "${CHANGED_LIST}")"
  read -r -a AFFECTED_PKGS <<< "${PKGS}"

  if [[ -n "${CHANGED_LIST}" && "${HAS_RUST}" == "0" ]]; then
    echo "  [fast] Non-Rust diff detected; running doctor.sh --strict and verifier self-tests"
    "${SCRIPT_DIR}/doctor.sh" --strict
    run_verifier_self_tests
    echo "  ✓ Stage 2 (--fast) passed"
    exit 0
  fi

  cd "${ROOT}"
  if [[ "${#AFFECTED_PKGS[@]}" -gt 0 && "${ROOT_MANIFEST}" == "0" ]]; then
    for pkg in "${AFFECTED_PKGS[@]}"; do
      run_test_pkg "${pkg}"
    done
    if [[ "${HAS_VERIFIERS}" == "1" ]]; then
      run_verifier_self_tests
    fi
    echo "  ✓ Stage 2 (--fast) passed (${#AFFECTED_PKGS[@]} affected crate(s))"
    exit 0
  fi

  echo "  [fast] Running full workspace cargo test + fuzz corpus replay"
  run_test_workspace
  run_verifier_self_tests
  bash "${SCRIPT_DIR}/fuzz.sh" --replay
  echo "  ✓ Stage 2 (--fast) passed"
  exit 0
fi

cd "${ROOT}"
run_verifier_self_tests
run_test_workspace
bash "${SCRIPT_DIR}/fuzz.sh" --replay
echo "  ✓ Stage 2 full test suite passed"
