#!/usr/bin/env bash
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "${SCRIPT_DIR}/../../.." && pwd)"
DIST_DIR="${1:-${SCRIPT_DIR}/dist}"
TARGET_DIR="${CARGO_TARGET_DIR:-${REPO_ROOT}/target}"

WASM_BINDGEN="${WASM_BINDGEN:-wasm-bindgen}"

command -v "${WASM_BINDGEN}" >/dev/null 2>&1 || {
  echo "error: wasm-bindgen-cli is required (cargo install wasm-bindgen-cli)" >&2
  exit 1
}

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
   "${SCRIPT_DIR}/sw.js" \
   "${SCRIPT_DIR}/icon.svg" \
   "${SCRIPT_DIR}/icon-192.png" \
   "${SCRIPT_DIR}/icon-512.png" \
   "${SCRIPT_DIR}/icon-512-maskable.png" \
   "${SCRIPT_DIR}/apple-touch-icon.png" \
   "${SCRIPT_DIR}/favicon.ico" \
   "${DIST_DIR}/"

echo "Built Mudroom PWA bundle in ${DIST_DIR}"
echo "Serve locally over http://127.0.0.1:8080 (with COOP/COEP headers if enabling threads)."
