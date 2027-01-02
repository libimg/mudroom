#!/usr/bin/env bash
# Wrapper for `mud map` (UI/API extractor, coverage evaluator, --affected, --update, --live)
set -euo pipefail
export PYTHONDONTWRITEBYTECODE=1

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
ROOT="$(cd "${SCRIPT_DIR}/.." && pwd)"

HAS_REPO_OR_HELP=0
for arg in "$@"; do
  case "${arg}" in
    --repo|--root|--repo=*|--root=*|-h|--help|help)
      HAS_REPO_OR_HELP=1
      break
      ;;
  esac
done

EXTRA_ARGS=()
if [[ "${HAS_REPO_OR_HELP}" == "0" ]]; then
  EXTRA_ARGS=(--repo "${ROOT}")
fi

MUD_BIN="${MUD_BIN:-${MUD_TEST_BIN:-}}"
if [[ -n "${MUD_BIN}" && -x "${MUD_BIN}" ]]; then
  exec "${MUD_BIN}" map ${EXTRA_ARGS[@]+"${EXTRA_ARGS[@]}"} "$@"
fi

# shellcheck source=_cargo_env.sh
source "${SCRIPT_DIR}/_cargo_env.sh"
scope_cargo_target_dir "${ROOT}"

OFFLINE_FLAG=()
if [[ "${CARGO_OFFLINE:-0}" == "1" ]]; then
  OFFLINE_FLAG=(--offline)
fi
LOCK_FLAG=()
if [[ -f "${ROOT}/Cargo.lock" ]]; then
  LOCK_FLAG=(--locked)
fi

exec cargo run -q \
  ${OFFLINE_FLAG[@]+"${OFFLINE_FLAG[@]}"} \
  ${LOCK_FLAG[@]+"${LOCK_FLAG[@]}"} \
  --manifest-path "${ROOT}/Cargo.toml" \
  -p mudroom-cli --bin mud -- map ${EXTRA_ARGS[@]+"${EXTRA_ARGS[@]}"} "$@"
