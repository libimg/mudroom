# Shared Cargo environment helpers for Mudroom verifiers.
# Respects explicit CARGO_HOME / CARGO_TARGET_DIR / RUSTUP_TOOLCHAIN / RUSTC_WRAPPER.
# When CARGO_TARGET_DIR is unset and a shared external build.target-dir is configured,
# isolates builds into a per-toolchain pool slot (<target-dir>/pool-<major.minor>-<slot>)
# and enables sccache when healthy.

_mudroom_toolchain_tag() {
  local raw_tc="${RUSTUP_TOOLCHAIN:-}"
  if [[ "${raw_tc}" =~ ^([0-9]+\.[0-9]+)(\.[0-9]+)?-(nightly|beta) ]]; then
    printf '%s-%s\n' "${BASH_REMATCH[1]}" "${BASH_REMATCH[3]}"
    return 0
  elif [[ "${raw_tc}" =~ ^([0-9]+\.[0-9]+)(\.|-|$) ]]; then
    printf '%s\n' "${BASH_REMATCH[1]}"
    return 0
  fi
  if command -v rustc >/dev/null 2>&1; then
    local ver=""
    ver="$(RUSTUP_AUTO_INSTALL=0 rustc --version 2>/dev/null || true)"
    if [[ "${ver}" =~ ^rustc[[:space:]]+([0-9]+\.[0-9]+)\.[0-9]+-(nightly|beta) ]]; then
      printf '%s-%s\n' "${BASH_REMATCH[1]}" "${BASH_REMATCH[2]}"
      return 0
    elif [[ "${ver}" =~ ^rustc[[:space:]]+([0-9]+\.[0-9]+)\. ]]; then
      printf '%s\n' "${BASH_REMATCH[1]}"
      return 0
    fi
  fi
  printf 'default\n'
}

configure_sccache_wrapper() {
  if [[ -n "${RUSTC_WRAPPER+x}" ]]; then
    return 0
  fi
  local sccache_bin=""
  sccache_bin="$(command -v sccache 2>/dev/null || true)"
  [[ -n "${sccache_bin}" ]] || return 0
  if "${sccache_bin}" --version >/dev/null 2>&1; then
    local stats_ok=0
    if command -v timeout >/dev/null 2>&1; then
      timeout 3 "${sccache_bin}" --show-stats >/dev/null 2>&1 && stats_ok=1
    else
      "${sccache_bin}" --show-stats >/dev/null 2>&1 && stats_ok=1
    fi
    if [[ "${stats_ok}" == "1" ]]; then
      export RUSTC_WRAPPER="${sccache_bin}"
    fi
  fi
  return 0
}

scope_cargo_target_dir() {
  local root="$1"
  configure_sccache_wrapper
  [[ -z "${CARGO_TARGET_DIR:-}" ]] || return 0

  local shared_target=""
  if command -v python3 >/dev/null 2>&1; then
    shared_target="$(python3 - "${root}" <<'PY' 2>/dev/null || true
import os, re, sys
try:
    import tomllib
except ImportError:
    tomllib = None

root = os.path.abspath(sys.argv[1])

def read_target_dir(path):
    if tomllib is not None:
        try:
            with open(path, "rb") as f:
                raw = tomllib.load(f).get("build", {}).get("target-dir", "")
            return raw.strip() if isinstance(raw, str) else ""
        except Exception:
            return ""
    in_build = False
    try:
        with open(path, "r", encoding="utf-8", errors="ignore") as f:
            for line in f:
                s = line.split("#", 1)[0].strip()
                if s.startswith("["):
                    in_build = s == "[build]"
                elif in_build:
                    m = re.match(r'^target-dir\s*=\s*"([^"]+)"', s)
                    if m:
                        return m.group(1).strip()
    except Exception:
        pass
    return ""

env_td = os.environ.get("CARGO_BUILD_TARGET_DIR", "").strip()
if env_td:
    env_td = os.path.expanduser(env_td)
    val = os.path.abspath(os.path.join(root, env_td)) if not os.path.isabs(env_td) else os.path.abspath(env_td)
    if os.path.commonpath([root, val]) != root:
        print(val)
    sys.exit(0)

cargo_home = os.environ.get("CARGO_HOME") or os.path.join(os.path.expanduser("~"), ".cargo")
for path in (
    os.path.join(root, ".cargo", "config.toml"),
    os.path.join(root, ".cargo", "config"),
    os.path.join(cargo_home, "config.toml"),
    os.path.join(cargo_home, "config"),
):
    if not os.path.isfile(path):
        continue
    val = read_target_dir(path)
    if val:
        val = os.path.expanduser(val)
        if not os.path.isabs(val):
            val = os.path.abspath(os.path.join(os.path.dirname(path), "..", val))
        else:
            val = os.path.abspath(val)
        if os.path.commonpath([root, val]) != root:
            print(val)
        break
PY
)"
  fi

  [[ -n "${shared_target}" ]] || return 0
  local tc_tag pool_slots slot ws_hash=""
  tc_tag="$(_mudroom_toolchain_tag)"
  pool_slots="${MUDROOM_CARGO_POOL_SLOTS:-4}"
  if [[ ! "${pool_slots}" =~ ^[1-9][0-9]*$ ]]; then
    pool_slots=4
  fi
  if (( 10#${pool_slots} == 1 )); then
    export CARGO_TARGET_DIR="${shared_target%/}/pool-${tc_tag}"
  else
    slot=0
    if command -v sha256sum >/dev/null 2>&1; then
      ws_hash="$(printf '%s' "${root}" | sha256sum | awk '{print substr($1, 1, 8)}')"
    elif command -v python3 >/dev/null 2>&1; then
      ws_hash="$(python3 -c 'import hashlib,sys; print(hashlib.sha256(sys.argv[1].encode()).hexdigest()[:8])' "${root}")"
    fi
    if [[ "${ws_hash}" =~ ^[0-9a-fA-F]{8}$ ]]; then
      slot=$(( 16#${ws_hash} % 10#${pool_slots} ))
    fi
    export CARGO_TARGET_DIR="${shared_target%/}/pool-${tc_tag}-${slot}"
  fi
  if [[ -z "${CARGO_INCREMENTAL:-}" ]]; then
    export CARGO_INCREMENTAL=0
  fi
}

desktop_sys_deps_available() {
  if [[ "$(uname -s)" != "Linux" ]]; then
    return 0
  fi
  command -v pkg-config >/dev/null 2>&1 && pkg-config --exists webkit2gtk-4.1 gtk+-3.0
}
