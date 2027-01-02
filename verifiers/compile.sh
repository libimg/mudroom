#!/usr/bin/env bash
# Stage 1: Rust fmt check, mudroom-core wasm32 check, & clippy lint (workspace, -p, or --changed-only)
set -euo pipefail
export PYTHONDONTWRITEBYTECODE=1

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
ROOT="$(cd "${SCRIPT_DIR}/.." && pwd)"
# shellcheck source=_cargo_env.sh
source "${SCRIPT_DIR}/_cargo_env.sh"

MODE="default" # default | changed | full | targeted
EXPLICIT_FILES=()
EXPLICIT_PKGS=()
POSITIONAL_TARGETS=()

usage() {
  cat <<'EOF'
Usage: verifiers/compile.sh [OPTIONS] [TARGET...]

Stage 1 compile/lint verification:
  (default)             Run `cargo fmt --all -- --check`, `mudroom-core` wasm32 check,
                        and `cargo clippy --locked --workspace --all-targets -- -D warnings`.
  --changed-only, --diff
                        Scope `cargo clippy` to affected `-p <crate>` packages on the primary
                        toolchain (falling back to `--workspace` when root Cargo.toml/Cargo.lock,
                        crates/mudroom-core/, verifiers/, or .github/ change, or when diff
                        metadata is unavailable).
  --files <LIST>        Explicit comma/semicolon/newline-separated paths (repeatable;
                        implies `--changed-only`).
  -p, --package <PKG>   Explicit Cargo package name to lint with `--all-targets` (repeatable).
  --full                Run full-workspace clippy, fmt, wasm32, and `cargo doc` (`RUSTDOCFLAGS=-D warnings`).
  -h, --help            Show this help message.
EOF
}

while [[ $# -gt 0 ]]; do
  case "$1" in
    --changed-only|--diff)
      [[ "${MODE}" == "full" ]] || MODE="changed"
      shift
      ;;
    --files)
      if [[ $# -lt 2 ]]; then
        echo "  ✗ --files requires a path or list argument" >&2
        exit 2
      fi
      EXPLICIT_FILES+=("$2")
      [[ "${MODE}" == "full" ]] || MODE="changed"
      shift 2
      ;;
    --full)
      MODE="full"
      shift
      ;;
    -p|--package)
      if [[ $# -lt 2 ]]; then
        echo "  ✗ $1 requires a package name" >&2
        exit 2
      fi
      EXPLICIT_PKGS+=("$2")
      [[ "${MODE}" == "default" ]] && MODE="targeted"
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
      POSITIONAL_TARGETS+=("$1")
      [[ "${MODE}" == "default" ]] && MODE="targeted"
      shift
      ;;
  esac
done

if [[ ! -f "${ROOT}/Cargo.toml" ]]; then
  echo "  ✗ Workspace Cargo.toml not found at ${ROOT}" >&2
  exit 1
fi

OFFLINE_FLAG=()
if [[ "${CARGO_OFFLINE:-0}" == "1" ]]; then
  OFFLINE_FLAG=(--offline)
fi
LOCK_FLAG=()
if [[ -f "${ROOT}/Cargo.lock" ]]; then
  LOCK_FLAG=(--locked)
fi

collect_changed_files() {
  if [[ "${#EXPLICIT_FILES[@]}" -gt 0 ]]; then
    local entry
    for entry in "${EXPLICIT_FILES[@]}"; do
      printf '%s\n' "${entry}" | tr ',;' '\n\n'
    done | sed -e 's|^[[:space:]]*||' -e 's|[[:space:]]*$||' -e 's|^\./||' -e '/^$/d' | LC_ALL=C sort -u
    return 0
  fi
  if [[ -n "${MUDROOM_CHANGED_FILES:-}" ]]; then
    printf '%s\n' "${MUDROOM_CHANGED_FILES}" | tr ',;' '\n\n' | sed -e 's|^[[:space:]]*||' -e 's|[[:space:]]*$||' -e 's|^\./||' -e '/^$/d' | LC_ALL=C sort -u
    return 0
  fi
  if [[ -e "${ROOT}/.git" ]] && command -v git >/dev/null 2>&1; then
    if ! git -C "${ROOT}" rev-parse --is-inside-work-tree >/dev/null 2>&1; then
      return 1
    fi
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
  return 1
}

classify_changed_paths() {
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

workspace_fallback = False
fallback_reason = ""
need_wasm32 = False
pkgs: list[str] = []
seen: set[str] = set()

for rel in files:
    if (
        rel in ("Cargo.toml", "Cargo.lock", "rust-toolchain", "rust-toolchain.toml")
        or rel == ".cargo" or rel.startswith(".cargo/")
        or rel == "crates/mudroom-core" or rel.startswith("crates/mudroom-core/")
        or rel == "verifiers" or rel.startswith("verifiers/")
        or rel == ".github" or rel.startswith(".github/")
    ):
        if rel.startswith("crates/mudroom-core/"):
            need_wasm32 = True
        workspace_fallback = True
        fallback_reason = f"shared root/core change ({rel})"
        break

    is_rust = rel.endswith(".rs") or rel.endswith("/Cargo.toml") or rel.endswith("/build.rs")
    if not is_rust:
        continue

    p = root / rel
    cur = p if p.is_dir() else p.parent
    found = ""
    while True:
        toml_path = cur / "Cargo.toml"
        if toml_path.is_file() and cur != root:
            found = read_pkg_name(toml_path)
            if found:
                break
        if cur == root or cur.parent == cur:
            break
        cur = cur.parent

    if not found:
        workspace_fallback = True
        fallback_reason = f"unmapped rust path ({rel})"
        break
    if found not in seen:
        seen.add(found)
        pkgs.append(found)

print(f"{1 if workspace_fallback else 0}|{1 if need_wasm32 else 0}|{fallback_reason}|{' '.join(pkgs)}")
PY
}

resolve_target_pkgs() {
  "${PYTHON3_BIN:-python3}" - "${ROOT}" "$@" <<'PY'
import pathlib, re, sys

try:
    import tomllib
except ImportError:
    tomllib = None

root = pathlib.Path(sys.argv[1]).resolve()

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

pkgs: list[str] = []
seen: set[str] = set()
for raw in sys.argv[2:]:
    cand = root / raw.removeprefix("./")
    resolved = ""
    if cand.exists():
        cur = cand if cand.is_dir() else cand.parent
        while True:
            toml_path = cur / "Cargo.toml"
            if toml_path.is_file() and cur != root:
                resolved = read_pkg_name(toml_path)
                break
            if cur == root or cur.parent == cur:
                break
            cur = cur.parent
    if not resolved:
        resolved = raw
    if resolved and resolved not in seen:
        seen.add(resolved)
        pkgs.append(resolved)
print(" ".join(pkgs))
PY
}

run_wasm32_check() {
  local has_wasm=0
  if command -v rustup >/dev/null 2>&1; then
    if rustup target list --installed 2>/dev/null | grep -qx "wasm32-unknown-unknown"; then
      has_wasm=1
    fi
  fi
  if [[ "${has_wasm}" == "1" ]]; then
    (
      cd "${ROOT}"
      cargo check ${OFFLINE_FLAG[@]+"${OFFLINE_FLAG[@]}"} ${LOCK_FLAG[@]+"${LOCK_FLAG[@]}"} -p mudroom-core --target wasm32-unknown-unknown
    )
    echo "  ✓ cargo check -p mudroom-core --target wasm32-unknown-unknown passed"
  elif [[ "${REQUIRE_WASM32:-0}" == "1" || "${CI:-}" == "true" ]]; then
    echo "  ✗ wasm32-unknown-unknown target not installed (required in CI / REQUIRE_WASM32=1)" >&2
    exit 1
  else
    echo "  ⚠ wasm32-unknown-unknown target not installed; skipping wasm32 check"
  fi
}

run_fmt_check() {
  (cd "${ROOT}" && cargo fmt --all -- --check)
  echo "  ✓ cargo fmt --all -- --check passed"
}

run_clippy_pkgs() {
  local pkg_args=()
  local has_desktop=0
  local pkg
  for pkg in "$@"; do
    if [[ "${pkg}" == "mudroom-desktop" ]]; then
      has_desktop=1
    else
      pkg_args+=(-p "${pkg}")
    fi
  done
  if [[ "${#pkg_args[@]}" -gt 0 ]]; then
    (
      cd "${ROOT}"
      cargo clippy ${OFFLINE_FLAG[@]+"${OFFLINE_FLAG[@]}"} ${LOCK_FLAG[@]+"${LOCK_FLAG[@]}"} "${pkg_args[@]}" --all-targets -- -D warnings
    )
    echo "  ✓ cargo clippy ${pkg_args[*]} --all-targets -- -D warnings passed"
  fi
  if [[ "${has_desktop}" == "1" ]]; then
    if desktop_sys_deps_available; then
      (
        cd "${ROOT}"
        cargo clippy ${OFFLINE_FLAG[@]+"${OFFLINE_FLAG[@]}"} ${LOCK_FLAG[@]+"${LOCK_FLAG[@]}"} -p mudroom-desktop --all-targets -- -D warnings
      )
      echo "  ✓ cargo clippy -p mudroom-desktop --all-targets -- -D warnings passed"
    elif [[ "${REQUIRE_DESKTOP:-0}" == "1" || "${CI:-}" == "true" ]]; then
      echo "  ✗ Linux desktop WebKitGTK deps (webkit2gtk-4.1, gtk+-3.0) not found (required in CI / REQUIRE_DESKTOP=1)" >&2
      exit 1
    else
      echo "  ⚠ webkit2gtk-4.1 / gtk+-3.0 dev headers absent; checking mudroom-desktop with --no-default-features"
      (
        cd "${ROOT}"
        cargo clippy ${OFFLINE_FLAG[@]+"${OFFLINE_FLAG[@]}"} ${LOCK_FLAG[@]+"${LOCK_FLAG[@]}"} -p mudroom-desktop --no-default-features --all-targets -- -D warnings
      )
      echo "  ✓ cargo clippy -p mudroom-desktop --no-default-features --all-targets -- -D warnings passed"
    fi
  fi
}

run_clippy_workspace() {
  if desktop_sys_deps_available; then
    (
      cd "${ROOT}"
      cargo clippy ${OFFLINE_FLAG[@]+"${OFFLINE_FLAG[@]}"} ${LOCK_FLAG[@]+"${LOCK_FLAG[@]}"} --workspace --all-targets -- -D warnings
    )
    echo "  ✓ cargo clippy --workspace --all-targets -- -D warnings passed (${RUSTUP_TOOLCHAIN:-default})"
  elif [[ "${REQUIRE_DESKTOP:-0}" == "1" || "${CI:-}" == "true" ]]; then
    echo "  ✗ Linux desktop WebKitGTK deps (webkit2gtk-4.1, gtk+-3.0) not found (required in CI / REQUIRE_DESKTOP=1)" >&2
    exit 1
  else
    echo "  ⚠ webkit2gtk-4.1 / gtk+-3.0 dev headers absent; linting workspace excluding mudroom-desktop native-webview"
    (
      cd "${ROOT}"
      cargo clippy ${OFFLINE_FLAG[@]+"${OFFLINE_FLAG[@]}"} ${LOCK_FLAG[@]+"${LOCK_FLAG[@]}"} --workspace --exclude mudroom-desktop --all-targets -- -D warnings
      cargo clippy ${OFFLINE_FLAG[@]+"${OFFLINE_FLAG[@]}"} ${LOCK_FLAG[@]+"${LOCK_FLAG[@]}"} -p mudroom-desktop --no-default-features --all-targets -- -D warnings
    )
    echo "  ✓ cargo clippy --workspace (desktop --no-default-features) --all-targets -- -D warnings passed (${RUSTUP_TOOLCHAIN:-default})"
  fi
}

scope_cargo_target_dir "${ROOT}"

if [[ "${MODE}" == "full" ]]; then
  echo "=== [Stage 1: Compile (--full)] Running fmt, wasm32, clippy, and rustdoc ==="
  run_fmt_check
  run_wasm32_check
  run_clippy_workspace
  if desktop_sys_deps_available; then
    (
      cd "${ROOT}"
      RUSTDOCFLAGS="-D warnings" cargo doc ${OFFLINE_FLAG[@]+"${OFFLINE_FLAG[@]}"} ${LOCK_FLAG[@]+"${LOCK_FLAG[@]}"} --no-deps --workspace
    )
  else
    (
      cd "${ROOT}"
      RUSTDOCFLAGS="-D warnings" cargo doc ${OFFLINE_FLAG[@]+"${OFFLINE_FLAG[@]}"} ${LOCK_FLAG[@]+"${LOCK_FLAG[@]}"} --no-deps --workspace --exclude mudroom-desktop
      RUSTDOCFLAGS="-D warnings" cargo doc ${OFFLINE_FLAG[@]+"${OFFLINE_FLAG[@]}"} ${LOCK_FLAG[@]+"${LOCK_FLAG[@]}"} --no-deps -p mudroom-desktop --no-default-features
    )
  fi
  echo "  ✓ cargo doc --no-deps --workspace passed"
elif [[ "${MODE}" == "targeted" ]]; then
  TARGET_PKGS=(${EXPLICIT_PKGS[@]+"${EXPLICIT_PKGS[@]}"})
  if [[ "${#POSITIONAL_TARGETS[@]}" -gt 0 ]]; then
    RESOLVED_STR="$(resolve_target_pkgs "${POSITIONAL_TARGETS[@]}")"
    read -r -a RESOLVED_ARR <<< "${RESOLVED_STR}"
    TARGET_PKGS+=(${RESOLVED_ARR[@]+"${RESOLVED_ARR[@]}"})
  fi
  echo "=== [Stage 1: Compile (targeted)] Running scoped clippy (${RUSTUP_TOOLCHAIN:-default}) ==="
  if [[ "${#TARGET_PKGS[@]}" -gt 0 ]]; then
    run_clippy_pkgs "${TARGET_PKGS[@]}"
  else
    run_clippy_workspace
  fi
elif [[ "${MODE}" == "changed" ]]; then
  CHANGED_OK=1
  CHANGED_LIST="$(collect_changed_files)" || CHANGED_OK=0
  if [[ "${CHANGED_OK}" -eq 0 ]]; then
    echo "=== [Stage 1: Compile (--changed-only)] No diff metadata; falling back to --workspace ==="
    run_fmt_check
    run_wasm32_check
    run_clippy_workspace
  elif [[ -z "${CHANGED_LIST}" ]]; then
    echo "=== [Stage 1: Compile (--changed-only)] 0 changed files; skipping cargo clippy ==="
  else
    CLASSIFICATION="$(classify_changed_paths "${CHANGED_LIST}")"
    IFS='|' read -r WS_FALLBACK NEED_WASM32 FALLBACK_REASON PKG_STR <<< "${CLASSIFICATION}"
    if [[ "${WS_FALLBACK}" == "1" ]]; then
      echo "=== [Stage 1: Compile (--changed-only)] Workspace fallback (${FALLBACK_REASON}) ==="
      run_fmt_check
      run_wasm32_check
      run_clippy_workspace
    elif [[ -n "${PKG_STR}" ]]; then
      read -r -a SCOPED_PKGS <<< "${PKG_STR}"
      echo "=== [Stage 1: Compile (--changed-only)] Scoped clippy -p ${SCOPED_PKGS[*]} ==="
      run_fmt_check
      [[ "${NEED_WASM32}" == "1" ]] && run_wasm32_check
      run_clippy_pkgs "${SCOPED_PKGS[@]}"
    else
      echo "=== [Stage 1: Compile (--changed-only)] Non-Rust diff; skipping clippy ==="
    fi
  fi
else
  echo "=== [Stage 1: Compile] Running fmt, mudroom-core wasm32, & workspace clippy ==="
  run_fmt_check
  run_wasm32_check
  run_clippy_workspace
fi

echo "  ✓ Stage 1 compile checks passed"
