#!/usr/bin/env bash
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "${SCRIPT_DIR}/../../.." && pwd)"
DIST_DIR="${1:-${SCRIPT_DIR}/dist}"

if [[ -z "${RUSTUP_TOOLCHAIN:-}" ]] && command -v rustc >/dev/null 2>&1 && command -v rustup >/dev/null 2>&1; then
  rustc_ver="$(rustc --version 2>/dev/null | awk '{print $2}')"
  rustc_maj="${rustc_ver%%.*}"
  rustc_min="${rustc_ver#*.}"
  rustc_min="${rustc_min%%.*}"
  if [[ "${rustc_maj:-0}" -lt 1 || ( "${rustc_maj:-0}" -eq 1 && "${rustc_min:-0}" -lt 95 ) ]]; then
    cand="$(rustup toolchain list 2>/dev/null | awk '{print $1}' | grep -E '^1\.(9[5-9]|[1-9][0-9]{2,})\.' | sort -V | tail -n 1 || true)"
    if [[ -n "${cand}" ]]; then
      export RUSTUP_TOOLCHAIN="${cand}"
    fi
  fi
fi

if [[ -n "${CARGO_TARGET_DIR:-}" ]]; then
  TARGET_DIR="${CARGO_TARGET_DIR}"
elif command -v python3 >/dev/null 2>&1; then
  TARGET_DIR="$(cargo metadata --manifest-path "${REPO_ROOT}/Cargo.toml" --format-version 1 --no-deps 2>/dev/null | python3 -c 'import json,sys; print(json.load(sys.stdin).get("target_directory",""))' 2>/dev/null || true)"
  TARGET_DIR="${TARGET_DIR:-${REPO_ROOT}/target}"
else
  TARGET_DIR="${REPO_ROOT}/target"
fi

WASM_BINDGEN="${WASM_BINDGEN:-wasm-bindgen}"

command -v "${WASM_BINDGEN}" >/dev/null 2>&1 || {
  echo "error: wasm-bindgen-cli is required (cargo install --locked wasm-bindgen-cli)" >&2
  exit 1
}

if [[ -f "${REPO_ROOT}/Cargo.lock" ]] && command -v python3 >/dev/null 2>&1; then
  lock_wb_ver="$(python3 - "${REPO_ROOT}/Cargo.lock" <<'PY' 2>/dev/null || true
import pathlib, sys
try:
    import tomllib
except ImportError:
    sys.exit(0)
data = tomllib.loads(pathlib.Path(sys.argv[1]).read_text(encoding="utf-8"))
for pkg in data.get("package", []):
    if pkg.get("name") == "wasm-bindgen":
        print(pkg.get("version", ""))
        break
PY
)"
  inst_wb_ver="$("${WASM_BINDGEN}" --version 2>/dev/null | awk '{print $2}' || true)"
  if [[ -n "${lock_wb_ver}" && -n "${inst_wb_ver}" && "${lock_wb_ver}" != "${inst_wb_ver}" ]]; then
    echo "error: wasm-bindgen-cli ${inst_wb_ver} does not match Cargo.lock wasm-bindgen ${lock_wb_ver}; run: cargo install --locked wasm-bindgen-cli --version ${lock_wb_ver}" >&2
    exit 1
  fi
fi

cargo build --manifest-path "${REPO_ROOT}/Cargo.toml" \
  --locked \
  -p mudroom-ui \
  --lib \
  --target wasm32-unknown-unknown \
  --release

WASM_PATH="${TARGET_DIR}/wasm32-unknown-unknown/release/mudroom_ui.wasm"
mkdir -p "${DIST_DIR}"

"${WASM_BINDGEN}" "${WASM_PATH}" \
  --out-dir "${DIST_DIR}" \
  --out-name mudroom_ui \
  --target web \
  --no-typescript

cp "${SCRIPT_DIR}/index.html" \
   "${SCRIPT_DIR}/manifest.webmanifest" \
   "${SCRIPT_DIR}/icon.svg" \
   "${SCRIPT_DIR}/icon-192.png" \
   "${SCRIPT_DIR}/icon-512.png" \
   "${SCRIPT_DIR}/icon-512-maskable.png" \
   "${SCRIPT_DIR}/apple-touch-icon.png" \
   "${SCRIPT_DIR}/favicon.ico" \
   "${DIST_DIR}/"

# Compute deterministic content hash across the shell bundle so PWA upgrades
# atomically rotate CACHE_NAME in the staged sw.js (leaving tracked sw.js clean).
hash_files() {
  if command -v sha256sum >/dev/null 2>&1; then
    cat "$@" | sha256sum | awk '{print substr($1, 1, 16)}'
  elif command -v shasum >/dev/null 2>&1; then
    cat "$@" | shasum -a 256 | awk '{print substr($1, 1, 16)}'
  elif command -v python3 >/dev/null 2>&1; then
    python3 - "$@" <<'PY'
import hashlib, pathlib, sys
h = hashlib.sha256()
for p in sys.argv[1:]:
    h.update(pathlib.Path(p).read_bytes())
print(h.hexdigest()[:16])
PY
  else
    echo "error: sha256sum, shasum, or python3 is required to hash PWA assets" >&2
    exit 1
  fi
}

CACHE_HASH="$(hash_files \
  "${DIST_DIR}/mudroom_ui.js" \
  "${DIST_DIR}/mudroom_ui_bg.wasm" \
  "${DIST_DIR}/index.html" \
  "${DIST_DIR}/manifest.webmanifest" \
  "${DIST_DIR}/icon.svg" \
  "${DIST_DIR}/icon-192.png" \
  "${DIST_DIR}/icon-512.png" \
  "${DIST_DIR}/icon-512-maskable.png" \
  "${DIST_DIR}/apple-touch-icon.png" \
  "${DIST_DIR}/favicon.ico" \
  "${SCRIPT_DIR}/sw.js")"
if [[ ! "${CACHE_HASH}" =~ ^[0-9a-f]{16}$ ]]; then
  echo "error: failed to compute 16-hex PWA cache hash (got '${CACHE_HASH}')" >&2
  exit 1
fi
sed "s/__CACHE_HASH__/${CACHE_HASH}/g" "${SCRIPT_DIR}/sw.js" > "${DIST_DIR}/sw.js"
if grep -q '__CACHE_HASH__' "${DIST_DIR}/sw.js"; then
  echo "error: unreplaced __CACHE_HASH__ placeholder in ${DIST_DIR}/sw.js" >&2
  exit 1
fi

echo "Built Mudroom PWA bundle in ${DIST_DIR} (cache=mudroom-ui-shell-${CACHE_HASH})"
echo "Serve locally over http://127.0.0.1:8080 (with COOP/COEP headers if enabling threads)."
