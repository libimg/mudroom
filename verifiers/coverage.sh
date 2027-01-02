#!/usr/bin/env bash
# Multi-layer Mudroom test coverage & ratchet verifier across:
#   1. Library crates (mudroom-core, mudroom-io, mudroom-catalog, mudroom-ui-core)
#   2. CLI (mudroom-cli Rust coverage + `mud` subcommand surface introspection)
#   3. UI (mudroom-ui-core + Chrome CDP V8 JS/CSS coverage + test_ui_e2e.sh integration)
set -euo pipefail
export PYTHONDONTWRITEBYTECODE=1

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
ROOT="$(cd "${SCRIPT_DIR}/.." && pwd)"
# shellcheck source=_cargo_env.sh
source "${SCRIPT_DIR}/_cargo_env.sh"

RUN_CODE=0
RUN_CLI=0
RUN_UI=0
RUN_API_MATRIX=0
JSON_OUT=0
CHECK_RATCHET=1
OUT_PATH=""
SUMMARY_MD=""
TARGET_DIR=""

MIN_LINE_PCT="${COVERAGE_MIN_LINE_PCT:-0}"
MIN_LIB_PCT="${COVERAGE_MIN_LIB_PCT:-0}"
MIN_CLI_PCT="${COVERAGE_MIN_CLI_PCT:-0}"
MIN_UI_PCT="${COVERAGE_MIN_UI_PCT:-0}"
MIN_CLI_SURFACE_PCT="${COVERAGE_MIN_CLI_SURFACE_PCT:-100}"
MIN_V8_JS_PCT="${COVERAGE_MIN_V8_JS_PCT:-0}"
MIN_CSS_PCT="${COVERAGE_MIN_CSS_PCT:-0}"
API_PARITY_MIN_PCT="${API_PARITY_MIN_PCT:-100.0}"
REQUIRE_UI_CDP="${REQUIRE_UI_CDP:-0}"

usage() {
  cat <<'EOF'
Usage: verifiers/coverage.sh [OPTIONS]

Multi-layer test coverage & ratchet verifier for Mudroom:
  --all                    Run all 4 layers: Library, CLI, UI, and API Parity Matrix (default).
  --code                   Run Library + CLI + UI Rust coverage (`cargo-llvm-cov` or
                           native `-C instrument-coverage` fallback).
  --cli                    Run CLI `--help` subcommand tree introspection.
  --ui                     Run UI Chrome CDP V8 JS & CSS coverage (and
                           `verifiers/test_ui_e2e.sh` when present).
  --api-matrix             Run Rust<->JS Host API parity gate (`api-parity-check --matrix`)
                           and enforce `API_PARITY_MIN_PCT` (default: 100.0).
  --no-check               Do not enforce `COVERAGE_MIN_*` / `API_PARITY_MIN_PCT` ratchet thresholds.
  --json                   Emit JSON report to stdout.
  --out <PATH>             Write JSON report to PATH.
  --summary-md <PATH>      Write Markdown summary table to PATH (also appends to
                           $GITHUB_STEP_SUMMARY when set).
  --target-dir <DIR>       Optional CARGO_TARGET_DIR override.
  -h, --help               Show this help message.

Ratchet environment variables:
  COVERAGE_MIN_LINE_PCT          Minimum workspace production line % (default: 0)
  COVERAGE_MIN_LIB_PCT           Minimum library crates line % (default: 0)
  COVERAGE_MIN_CLI_PCT           Minimum mudroom-cli line % (default: 0)
  COVERAGE_MIN_UI_PCT            Minimum mudroom-ui-core line % (default: 0)
  COVERAGE_MIN_CLI_SURFACE_PCT   Minimum CLI subcommand surface % (default: 100)
  COVERAGE_MIN_V8_JS_PCT         Minimum UI Chrome CDP V8 JS byte % (default: 0)
  COVERAGE_MIN_CSS_PCT           Minimum UI Chrome CDP CSS byte % (default: 0)
  API_PARITY_MIN_PCT             Minimum Rust<->JS API parity matrix % (default: 100.0)
  REQUIRE_UI_CDP=1               Fail if headless Chrome is unavailable for UI CDP
EOF
}

while [[ $# -gt 0 ]]; do
  case "$1" in
    --all) RUN_CODE=1; RUN_CLI=1; RUN_UI=1; RUN_API_MATRIX=1; shift ;;
    --code) RUN_CODE=1; shift ;;
    --cli) RUN_CLI=1; shift ;;
    --ui) RUN_UI=1; shift ;;
    --api-matrix) RUN_API_MATRIX=1; shift ;;
    --no-check) CHECK_RATCHET=0; shift ;;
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

if [[ "${RUN_CODE}" -eq 0 && "${RUN_CLI}" -eq 0 && "${RUN_UI}" -eq 0 && "${RUN_API_MATRIX}" -eq 0 ]]; then
  RUN_CODE=1
  RUN_CLI=1
  RUN_UI=1
  RUN_API_MATRIX=1
fi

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
if [[ -f "${ROOT}/Cargo.lock" ]]; then
  LOCK_FLAG=(--locked)
fi

SCRATCH_DIR="$(mktemp -d "${TMPDIR:-/tmp}/mudroom_coverage.XXXXXX")"
trap 'rm -rf "${SCRATCH_DIR}"' EXIT

RAW_COV_JSON="${SCRATCH_DIR}/llvm_cov.json"
CLI_SURFACE_JSON="${SCRATCH_DIR}/cli_surface.json"
UI_CDP_JSON="${SCRATCH_DIR}/ui_cdp.json"
API_MATRIX_JSON="${SCRATCH_DIR}/api_matrix.json"

# --- Layer 1 & Rust Code Coverage (cargo-llvm-cov or native llvm-tools-preview) ---
COV_BACKEND="skipped"
if [[ "${RUN_CODE}" -eq 1 ]]; then
  echo "=== [Coverage: Rust] Collecting Library, CLI & UI-Core coverage ==="
  cd "${ROOT}"
  COV_EXCLUDES=()
  if ! desktop_sys_deps_available; then
    if [[ "${REQUIRE_DESKTOP:-0}" == "1" || "${CI:-}" == "true" ]]; then
      echo "  ✗ Linux desktop WebKitGTK deps (webkit2gtk-4.1, gtk+-3.0) not found (required in CI / REQUIRE_DESKTOP=1)" >&2
      exit 1
    fi
    echo "  ⚠ webkit2gtk-4.1 / gtk+-3.0 dev headers absent; excluding mudroom-desktop from workspace coverage"
    COV_EXCLUDES=(--exclude mudroom-desktop)
  fi
  if command -v cargo-llvm-cov >/dev/null 2>&1; then
    COV_BACKEND="cargo-llvm-cov"
    CARGO_PROFILE_DEV_DEBUG="${CARGO_PROFILE_DEV_DEBUG:-0}" \
    CARGO_PROFILE_TEST_DEBUG="${CARGO_PROFILE_TEST_DEBUG:-0}" \
      cargo llvm-cov ${OFFLINE_FLAG[@]+"${OFFLINE_FLAG[@]}"} ${LOCK_FLAG[@]+"${LOCK_FLAG[@]}"} \
        --workspace ${COV_EXCLUDES[@]+"${COV_EXCLUDES[@]}"} --no-fail-fast --json --summary-only --output-path "${RAW_COV_JSON}"
  else
    SYSROOT="$(rustc --print sysroot)"
    HOST_TRIPLE="$(rustc -vV | awk '/^host:/ {print $2}')"
    LLVM_BIN_DIR="${SYSROOT}/lib/rustlib/${HOST_TRIPLE}/bin"
    LLVM_PROFDATA="${LLVM_BIN_DIR}/llvm-profdata"
    LLVM_COV="${LLVM_BIN_DIR}/llvm-cov"
    if [[ ! -x "${LLVM_PROFDATA}" || ! -x "${LLVM_COV}" ]]; then
      echo "  ✗ Neither cargo-llvm-cov nor llvm-tools-preview (${LLVM_BIN_DIR}) is installed" >&2
      exit 1
    fi
    COV_BACKEND="llvm-tools-preview"
    PROF_DIR="${SCRATCH_DIR}/profraw"
    mkdir -p "${PROF_DIR}"
    export LLVM_PROFILE_FILE="${PROF_DIR}/mudroom_%p_%m.profraw"
    export RUSTFLAGS="${RUSTFLAGS:-} -C instrument-coverage"
    export CARGO_INCREMENTAL=0
    cargo test ${OFFLINE_FLAG[@]+"${OFFLINE_FLAG[@]}"} ${LOCK_FLAG[@]+"${LOCK_FLAG[@]}"} \
      --workspace ${COV_EXCLUDES[@]+"${COV_EXCLUDES[@]}"} --no-fail-fast
    PROFDATA="${SCRATCH_DIR}/mudroom.profdata"
    "${LLVM_PROFDATA}" merge -sparse "${PROF_DIR}"/*.profraw -o "${PROFDATA}"
    BINS_LIST=()
    while IFS= read -r bin_path; do
      [[ -n "${bin_path}" && -x "${bin_path}" ]] && BINS_LIST+=("--object" "${bin_path}")
    done < <(
      cargo test ${OFFLINE_FLAG[@]+"${OFFLINE_FLAG[@]}"} ${LOCK_FLAG[@]+"${LOCK_FLAG[@]}"} \
        --workspace ${COV_EXCLUDES[@]+"${COV_EXCLUDES[@]}"} --no-run --message-format=json \
      | "${PYTHON3_BIN:-python3}" -c '
import json, sys
for line in sys.stdin:
    try:
        msg = json.loads(line)
    except Exception:
        continue
    if msg.get("reason") == "compiler-artifact" and msg.get("executable"):
        print(msg["executable"])
' | sort -u
    )
    if [[ "${#BINS_LIST[@]}" -eq 0 ]]; then
      echo "  ✗ No instrumented test binaries discovered for llvm-cov export" >&2
      exit 1
    fi
    "${LLVM_COV}" export -format=text -summary-only -instr-profile="${PROFDATA}" \
      "${BINS_LIST[@]}" > "${RAW_COV_JSON}"
  fi
fi

# --- Layer 2: CLI Surface Introspection (`mud --help` & subcommands) ---
if [[ "${RUN_CLI}" -eq 1 ]]; then
  echo "=== [Coverage: CLI] Building & introspecting mud CLI surface ==="
  cd "${ROOT}"
  MUD_BIN="$(
    cargo build ${OFFLINE_FLAG[@]+"${OFFLINE_FLAG[@]}"} ${LOCK_FLAG[@]+"${LOCK_FLAG[@]}"} \
      -p mudroom-cli --bin mud --message-format=json \
    | "${PYTHON3_BIN:-python3}" -c '
import json, sys
exe = ""
for line in sys.stdin:
    try:
        m = json.loads(line)
    except Exception:
        continue
    if m.get("reason") == "compiler-artifact" and m.get("target", {}).get("name") == "mud":
        exe = m.get("executable") or ""
print(exe)
'
  )"
  if [[ -z "${MUD_BIN}" || ! -x "${MUD_BIN}" ]]; then
    echo "  ✗ Failed to locate built mud binary" >&2
    exit 1
  fi
  "${PYTHON3_BIN:-python3}" - "${ROOT}" "${MUD_BIN}" "${CLI_SURFACE_JSON}" <<'PY'
import json, pathlib, re, subprocess, sys

root = pathlib.Path(sys.argv[1])
mud_bin = sys.argv[2]
out_path = pathlib.Path(sys.argv[3])

main_rs = (root / "crates" / "mudroom-cli" / "src" / "main.rs").read_text(encoding="utf-8")
m = re.search(r"\benum\s+Cmd\s*\{([^}]*)\}", main_rs, re.DOTALL)
variants = []
if m:
    for line in m.group(1).splitlines():
        s = line.strip()
        if s and not s.startswith(("#[", "//")):
            vm = re.match(r"^([A-Z][A-Za-z0-9_]*)\b", s)
            if vm:
                snake = re.sub(r"(?<!^)(?=[A-Z])", "_", vm.group(1)).lower().replace("_", "-")
                variants.append(snake)

root_help = subprocess.run([mud_bin, "--help"], text=True, capture_output=True, check=False)
if root_help.returncode != 0:
    print(f"error: mud --help failed ({root_help.returncode}): {root_help.stderr}", file=sys.stderr)
    sys.exit(1)

exercised = []
missing = []
for sub in variants:
    res = subprocess.run([mud_bin, sub, "--help"], text=True, capture_output=True, check=False)
    if res.returncode == 0 and sub in root_help.stdout:
        exercised.append(sub)
    else:
        missing.append(sub)

total = len(variants)
pct = (100.0 * len(exercised) / total) if total > 0 else 100.0
out_path.write_text(json.dumps({
    "subcommands_total": total,
    "subcommands_exercised": len(exercised),
    "subcommands_missing": missing,
    "pct": round(pct, 2),
}, indent=2), encoding="utf-8")
PY
fi

# --- Layer 3: UI Chrome CDP V8 JS/CSS Coverage & test_ui_e2e.sh Integration ---
if [[ "${RUN_UI}" -eq 1 ]]; then
  echo "=== [Coverage: UI] Measuring Chrome CDP V8 JS/CSS coverage ==="
  cd "${ROOT}"
  if [[ -z "${MUD_BIN:-}" ]]; then
    MUD_BIN="$(
      cargo build ${OFFLINE_FLAG[@]+"${OFFLINE_FLAG[@]}"} ${LOCK_FLAG[@]+"${LOCK_FLAG[@]}"} \
        -p mudroom-cli --bin mud --message-format=json \
      | "${PYTHON3_BIN:-python3}" -c '
import json, sys
exe = ""
for line in sys.stdin:
    try:
        m = json.loads(line)
    except Exception:
        continue
    if m.get("reason") == "compiler-artifact" and m.get("target", {}).get("name") == "mud":
        exe = m.get("executable") or ""
print(exe)
'
    )"
  fi
  if [[ -z "${MUD_BIN}" || ! -x "${MUD_BIN}" ]]; then
    echo "  ✗ Failed to locate built mud binary for UI coverage" >&2
    exit 1
  fi
  if [[ -z "${UI_E2E_HARNESS_BIN:-}" ]]; then
    UI_E2E_HARNESS_BIN="$(
      cargo build ${OFFLINE_FLAG[@]+"${OFFLINE_FLAG[@]}"} ${LOCK_FLAG[@]+"${LOCK_FLAG[@]}"} \
        -p mudroom-server --example ui_e2e_harness --message-format=json \
      | "${PYTHON3_BIN:-python3}" -c '
import json, sys
exe = ""
for line in sys.stdin:
    try:
        m = json.loads(line)
    except Exception:
        continue
    if m.get("reason") == "compiler-artifact" and m.get("target", {}).get("name") == "ui_e2e_harness":
        exe = m.get("executable") or ""
print(exe)
'
    )"
  fi
  if [[ -z "${UI_E2E_HARNESS_BIN}" || ! -x "${UI_E2E_HARNESS_BIN}" ]]; then
    echo "  ✗ Failed to locate built ui_e2e_harness binary for UI coverage" >&2
    exit 1
  fi

  UI_E2E_STATUS="absent"
  if [[ -f "${SCRIPT_DIR}/test_ui_e2e.sh" ]]; then
    echo "  [ui] Found verifiers/test_ui_e2e.sh; running UI E2E suite"
    E2E_JSON="${SCRATCH_DIR}/ui_e2e.json"
    E2E_LOG="${SCRATCH_DIR}/ui_e2e.log"
    E2E_ARGS=(--mud-bin "${MUD_BIN}" --harness-bin "${UI_E2E_HARNESS_BIN}" --json "${E2E_JSON}")
    if [[ "${REQUIRE_UI_CDP}" != "1" ]]; then
      E2E_ARGS+=(--skip-if-no-chrome)
    fi
    if bash "${SCRIPT_DIR}/test_ui_e2e.sh" "${E2E_ARGS[@]}" | tee "${E2E_LOG}"; then
      UI_E2E_STATUS="passed"
    else
      echo "  ✗ verifiers/test_ui_e2e.sh failed" >&2
      exit 1
    fi

    "${PYTHON3_BIN:-python3}" - "${ROOT}" "${E2E_JSON}" "${E2E_LOG}" "${REQUIRE_UI_CDP}" "${UI_CDP_JSON}" <<'PY'
import json, pathlib, sys

root = pathlib.Path(sys.argv[1])
e2e_json_path = pathlib.Path(sys.argv[2])
e2e_log_path = pathlib.Path(sys.argv[3])
require_cdp = sys.argv[4] == "1"
out_path = pathlib.Path(sys.argv[5])

ui_dir = None
for cand in ("web", "web/dist"):
    p = root / cand
    if (p / "index.html").is_file():
        ui_dir = p
        break
ui_rel = str(ui_dir.relative_to(root)) if ui_dir is not None else "web"

e2e_report = None
if e2e_json_path.is_file():
    e2e_report = json.loads(e2e_json_path.read_text(encoding="utf-8"))
elif e2e_log_path.is_file():
    for line in e2e_log_path.read_text(encoding="utf-8", errors="replace").splitlines():
        if "E2E JSON:" in line:
            raw = line.split("E2E JSON:", 1)[1].strip()
            e2e_report = json.loads(raw)
            break

if e2e_report is None:
    if require_cdp:
        print("error: verifiers/test_ui_e2e.sh did not emit E2E JSON and REQUIRE_UI_CDP=1", file=sys.stderr)
        sys.exit(1)
    out_path.write_text(json.dumps({
        "status": "skipped",
        "reason": "chrome binary unavailable",
        "ui_dir": ui_rel,
        "ui_e2e_status": "skipped",
        "v8_js_pct": 0.0,
        "css_pct": 0.0,
    }, indent=2), encoding="utf-8")
    sys.exit(0)

cov = e2e_report.get("coverage") or {}
js_cov_obj = cov.get("js") or {}
css_cov_obj = cov.get("css") or {}
js_cov = int(js_cov_obj.get("covered_bytes") or 0)
js_tot = int(js_cov_obj.get("total_bytes") or 0)
js_pct = float(js_cov_obj.get("pct") if js_cov_obj.get("pct") is not None else ((100.0 * js_cov / js_tot) if js_tot > 0 else 0.0))
css_cov = int(css_cov_obj.get("covered_bytes") or 0)
css_tot = int(css_cov_obj.get("total_bytes") or 0)
css_pct = float(css_cov_obj.get("pct") if css_cov_obj.get("pct") is not None else ((100.0 * css_cov / css_tot) if css_tot > 0 else 0.0))

out_path.write_text(json.dumps({
    "status": "passed",
    "ui_dir": ui_rel,
    "ui_e2e_status": "passed",
    "v8_js_bytes_covered": js_cov,
    "v8_js_bytes_total": js_tot,
    "v8_js_pct": round(js_pct, 2),
    "css_bytes_covered": css_cov,
    "css_bytes_total": css_tot,
    "css_pct": round(css_pct, 2),
}, indent=2), encoding="utf-8")
PY
  else
  CHROME_BIN="${CHROME_BIN:-}"
  if [[ -z "${CHROME_BIN}" ]]; then
    for cand in google-chrome chromium chromium-browser; do
      if command -v "${cand}" >/dev/null 2>&1; then
        CHROME_BIN="$(command -v "${cand}")"
        break
      fi
    done
  fi

  "${PYTHON3_BIN:-python3}" - "${ROOT}" "${UI_E2E_HARNESS_BIN}" "${CHROME_BIN}" "${UI_E2E_STATUS}" "${REQUIRE_UI_CDP}" "${SCRATCH_DIR}" "${UI_CDP_JSON}" <<'PY'
import json, os, pathlib, re, subprocess, sys, time, urllib.parse

root = pathlib.Path(sys.argv[1])
harness_bin = sys.argv[2]
chrome_bin = sys.argv[3]
ui_e2e_status = sys.argv[4]
require_cdp = sys.argv[5] == "1"
scratch = pathlib.Path(sys.argv[6])
out_path = pathlib.Path(sys.argv[7])

# Serve web/dist or web/.
ui_dir = None
for cand in ("web/dist", "web"):
    p = root / cand
    if (p / "index.html").is_file():
        ui_dir = p
        break

if ui_dir is None:
    if require_cdp:
        print("error: no web index.html directory found and REQUIRE_UI_CDP=1", file=sys.stderr)
        sys.exit(1)
    out_path.write_text(json.dumps({
        "status": "skipped",
        "reason": "no web index.html directory found",
        "ui_e2e_status": ui_e2e_status,
        "v8_js_pct": 0.0,
        "css_pct": 0.0,
    }, indent=2), encoding="utf-8")
    sys.exit(0)

ui_rel = str(ui_dir.relative_to(root))
serve_dir = ui_dir

if not chrome_bin:
    if require_cdp:
        print("error: headless Chrome not found and REQUIRE_UI_CDP=1", file=sys.stderr)
        sys.exit(1)
    out_path.write_text(json.dumps({
        "status": "skipped",
        "reason": "chrome binary unavailable",
        "ui_dir": str(ui_dir.relative_to(root)),
        "ui_e2e_status": ui_e2e_status,
        "v8_js_pct": 0.0,
        "css_pct": 0.0,
    }, indent=2), encoding="utf-8")
    sys.exit(0)

class CdpPipe:
    def __init__(self, binary: str, profile_dir: pathlib.Path) -> None:
        r_in, w_in = os.pipe()
        r_out, w_out = os.pipe()
        self._stderr = (scratch / "chrome_stderr.log").open("wb")
        def _fds() -> None:
            ri, wo = r_in, w_out
            if wo == 3:
                wo = os.dup(wo)
            os.dup2(ri, 3)
            os.dup2(wo, 4)
            os.set_inheritable(3, True)
            os.set_inheritable(4, True)
            for fd in (ri, wo, r_in, w_out):
                if fd not in (3, 4):
                    try:
                        os.close(fd)
                    except OSError:
                        pass
        resolved_chrome = pathlib.Path(binary).resolve()
        sibling_chrome = resolved_chrome.parent / "chrome"
        exec_chrome = (
            str(sibling_chrome)
            if resolved_chrome.name == "google-chrome" and sibling_chrome.is_file() and os.access(sibling_chrome, os.X_OK)
            else binary
        )
        os.set_inheritable(r_in, True)
        os.set_inheritable(w_out, True)
        self.proc = subprocess.Popen(
            [
                exec_chrome,
                "--headless=new",
                "--no-sandbox",
                "--disable-gpu",
                "--disable-dev-shm-usage",
                "--no-first-run",
                "--no-default-browser-check",
                "--disable-background-networking",
                "--disable-extensions",
                f"--user-data-dir={profile_dir}",
                "--remote-debugging-pipe",
                "about:blank",
            ],
            pass_fds=tuple(sorted({3, 4, r_in, w_out})),
            preexec_fn=_fds,
            stdin=subprocess.DEVNULL,
            stdout=subprocess.DEVNULL,
            stderr=self._stderr,
        )
        os.close(r_in)
        os.close(w_out)
        self._w = os.fdopen(w_in, "wb", buffering=0)
        self._r = os.fdopen(r_out, "rb", buffering=0)
        self._buf = bytearray()
        self._next_id = 1
        self.events: list[dict] = []

    def _read_msg(self, timeout: float = 15.0) -> dict:
        import select
        deadline = time.monotonic() + timeout
        while True:
            idx = self._buf.find(b"\x00")
            if idx != -1:
                raw = bytes(self._buf[:idx])
                del self._buf[:idx + 1]
                if raw:
                    return json.loads(raw.decode("utf-8", errors="replace"))
            rem = deadline - time.monotonic()
            if rem <= 0:
                raise TimeoutError("CDP pipe read timed out")
            rdy, _, _ = select.select([self._r.fileno()], [], [], min(rem, 0.5))
            if rdy:
                chunk = os.read(self._r.fileno(), 65536)
                if not chunk:
                    raise EOFError("CDP pipe closed")
                self._buf.extend(chunk)

    def call(self, method: str, params: dict | None = None, session_id: str | None = None, timeout: float = 15.0) -> dict:
        cid = self._next_id
        self._next_id += 1
        msg: dict = {"id": cid, "method": method}
        if params is not None:
            msg["params"] = params
        if session_id is not None:
            msg["sessionId"] = session_id
        self._w.write(json.dumps(msg).encode("utf-8") + b"\x00")
        while True:
            ev = self._read_msg(timeout=timeout)
            if ev.get("id") == cid:
                if "error" in ev:
                    raise RuntimeError(f"CDP {method} error: {ev['error']}")
                return ev.get("result", {})
            self.events.append(ev)

    def close(self) -> None:
        try:
            self.call("Browser.close", timeout=3.0)
        except Exception:
            pass
        for h in (self._w, self._r, self._stderr):
            try:
                h.close()
            except Exception:
                pass
        try:
            self.proc.terminate()
            self.proc.wait(timeout=3)
        except Exception:
            try:
                self.proc.kill()
            except Exception:
                pass

srv = subprocess.Popen(
    [harness_bin, "--no-config", "--port", "0", "--web-dir", str(serve_dir)],
    cwd=str(root),
    stdout=subprocess.PIPE,
    stderr=subprocess.PIPE,
    text=True,
)
base_url = ""
try:
    deadline = time.monotonic() + 10.0
    assert srv.stdout is not None
    while time.monotonic() < deadline:
        line = srv.stdout.readline()
        if not line:
            break
        if "listening on " in line:
            base_url = line.split("listening on ", 1)[1].strip().rstrip("/")
            break
    if not base_url:
        err_msg = srv.stderr.read() if srv.stderr is not None else ""
        raise RuntimeError(f"ui_e2e_harness did not emit listening URL (stderr: {err_msg.strip()})")

    cdp = CdpPipe(chrome_bin, scratch / "chrome_profile")
    try:
        targets = cdp.call("Target.getTargets").get("targetInfos", [])
        page_id = next((t["targetId"] for t in targets if t.get("type") == "page"), None)
        if not page_id:
            page_id = cdp.call("Target.createTarget", {"url": "about:blank"})["targetId"]
        sid = cdp.call("Target.attachToTarget", {"targetId": page_id, "flatten": True})["sessionId"]

        cdp.call("Page.enable", session_id=sid)
        cdp.call("DOM.enable", session_id=sid)
        cdp.call("CSS.enable", session_id=sid)
        cdp.call("CSS.startRuleUsageTracking", session_id=sid)
        cdp.call("Profiler.enable", session_id=sid)
        cdp.call("Profiler.startPreciseCoverage", {"callCount": True, "detailed": True}, session_id=sid)

        js_masks: dict[str, bytearray] = {}
        css_sheets: dict[str, int] = {}
        css_used: dict[str, bytearray] = {}

        def record_js_cov(res: dict) -> None:
            for sc in res.get("result") or []:
                url = sc.get("url") or ""
                if url and not url.startswith(base_url):
                    continue
                key = url or f"inline:{sc.get('scriptId')}"
                max_end = 0
                ranges = []
                for fn in sc.get("functions") or []:
                    for r in fn.get("ranges") or []:
                        s, e, c = int(r["startOffset"]), int(r["endOffset"]), int(r["count"])
                        max_end = max(max_end, e)
                        ranges.append((s, e, c))
                if max_end == 0:
                    continue
                mask = js_masks.setdefault(key, bytearray(max_end))
                if len(mask) < max_end:
                    mask.extend(bytearray(max_end - len(mask)))
                snap = bytearray(max_end)
                for s, e, c in sorted(ranges, key=lambda t: (-(t[1] - t[0]), t[0])):
                    s = max(0, min(s, max_end))
                    e = max(s, min(e, max_end))
                    if e > s:
                        snap[s:e] = (b"\x01" if c > 0 else b"\x00") * (e - s)
                for i in range(max_end):
                    if snap[i]:
                        mask[i] = 1

        for vw, vh in ((1440, 900), (390, 844)):
            cdp.call("Emulation.setDeviceMetricsOverride", {
                "width": vw, "height": vh, "deviceScaleFactor": 1, "mobile": vw < 720,
            }, session_id=sid)
            cdp.call("Page.navigate", {"url": f"{base_url}/"}, session_id=sid)
            time.sleep(0.8)
            record_js_cov(cdp.call("Profiler.takePreciseCoverage", session_id=sid))

        # Gather CSS rule usage and sheet lengths.
        rule_usage = cdp.call("CSS.stopRuleUsageTracking", session_id=sid).get("ruleUsage", [])
        for ev in cdp.events:
            if ev.get("method") == "CSS.styleSheetAdded":
                hdr = ev.get("params", {}).get("header", {})
                sid_css = hdr.get("styleSheetId")
                length = int(hdr.get("length") or 0)
                if sid_css and length > 0:
                    css_sheets[sid_css] = length
                    css_used.setdefault(sid_css, bytearray(length))
        for ru in rule_usage:
            sid_css = ru.get("styleSheetId")
            if sid_css in css_used and ru.get("used"):
                s = max(0, int(ru["startOffset"]))
                e = min(len(css_used[sid_css]), int(ru["endOffset"]))
                for i in range(s, e):
                    css_used[sid_css][i] = 1

        js_total = sum(len(m) for m in js_masks.values())
        js_cov = sum(m.count(1) for m in js_masks.values())
        css_total = sum(css_sheets.values())
        css_cov = sum(m.count(1) for m in css_used.values())

        js_pct = (100.0 * js_cov / js_total) if js_total > 0 else 100.0
        css_pct = (100.0 * css_cov / css_total) if css_total > 0 else 100.0

        out_path.write_text(json.dumps({
            "status": "passed",
            "ui_dir": ui_rel,
            "ui_e2e_status": ui_e2e_status,
            "v8_js_bytes_covered": js_cov,
            "v8_js_bytes_total": js_total,
            "v8_js_pct": round(js_pct, 2),
            "css_bytes_covered": css_cov,
            "css_bytes_total": css_total,
            "css_pct": round(css_pct, 2),
            "scripts_measured": len(js_masks),
            "stylesheets_measured": len(css_sheets),
        }, indent=2), encoding="utf-8")
    finally:
        cdp.close()
finally:
    srv.terminate()
    try:
        srv.wait(timeout=3)
    except Exception:
        srv.kill()
PY
  fi
fi

# --- Layer 4: Rust<->JS Host API Parity Matrix (`api-parity-check --matrix`) ---
if [[ "${RUN_API_MATRIX}" -eq 1 ]]; then
  echo "=== [Coverage: API Matrix] Running Rust<->JS Host API parity gate ===" >&2
  cd "${ROOT}"
  API_PARITY_BIN="$(
    cargo build ${OFFLINE_FLAG[@]+"${OFFLINE_FLAG[@]}"} ${LOCK_FLAG[@]+"${LOCK_FLAG[@]}"} \
      -p mudroom-api --bin api-parity-check --message-format=json \
    | "${PYTHON3_BIN:-python3}" -c '
import json, sys
exe = ""
for line in sys.stdin:
    try:
        m = json.loads(line)
    except Exception:
        continue
    if m.get("reason") == "compiler-artifact" and m.get("target", {}).get("name") == "api-parity-check":
        exe = m.get("executable") or ""
print(exe)
'
  )"
  if [[ -z "${API_PARITY_BIN}" || ! -x "${API_PARITY_BIN}" ]]; then
    echo "  ✗ Failed to locate built api-parity-check binary" >&2
    exit 1
  fi
  API_MIN_EFF="${API_PARITY_MIN_PCT}"
  if [[ "${CHECK_RATCHET}" -eq 0 ]]; then
    API_MIN_EFF="0"
  fi
  API_EXTRA_FLAGS=()
  if [[ "${REQUIRE_UI_CDP}" == "1" ]]; then
    API_EXTRA_FLAGS+=(--require-chrome)
  fi
  if [[ "${JSON_OUT}" -eq 1 ]]; then
    "${API_PARITY_BIN}" --root "${ROOT}" --matrix --min-pct "${API_MIN_EFF}" ${API_EXTRA_FLAGS[@]+"${API_EXTRA_FLAGS[@]}"} --out "${API_MATRIX_JSON}" >/dev/null || true
  else
    "${API_PARITY_BIN}" --root "${ROOT}" --matrix --min-pct "${API_MIN_EFF}" ${API_EXTRA_FLAGS[@]+"${API_EXTRA_FLAGS[@]}"} --out "${API_MATRIX_JSON}" || true
  fi
  if [[ ! -s "${API_MATRIX_JSON}" ]]; then
    echo "  ✗ api-parity-check did not produce ${API_MATRIX_JSON}" >&2
    exit 1
  fi
fi

# --- Aggregate Multi-Layer Report & Enforce Ratchets ---
"${PYTHON3_BIN:-python3}" - \
  "${ROOT}" \
  "${RAW_COV_JSON}" \
  "${CLI_SURFACE_JSON}" \
  "${UI_CDP_JSON}" \
  "${API_MATRIX_JSON}" \
  "${COV_BACKEND}" \
  "${CHECK_RATCHET}" \
  "${MIN_LINE_PCT}" \
  "${MIN_LIB_PCT}" \
  "${MIN_CLI_PCT}" \
  "${MIN_UI_PCT}" \
  "${MIN_CLI_SURFACE_PCT}" \
  "${MIN_V8_JS_PCT}" \
  "${MIN_CSS_PCT}" \
  "${API_PARITY_MIN_PCT}" \
  "${JSON_OUT}" \
  "${OUT_PATH}" \
  "${SUMMARY_MD}" <<'PY'
import json, os, pathlib, sys

root = pathlib.Path(sys.argv[1]).resolve()
raw_cov_path = pathlib.Path(sys.argv[2])
cli_surf_path = pathlib.Path(sys.argv[3])
ui_cdp_path = pathlib.Path(sys.argv[4])
api_matrix_path = pathlib.Path(sys.argv[5])
cov_backend = sys.argv[6]
check_ratchet = sys.argv[7] == "1"
min_line_pct = float(sys.argv[8])
min_lib_pct = float(sys.argv[9])
min_cli_pct = float(sys.argv[10])
min_ui_pct = float(sys.argv[11])
min_cli_surf_pct = float(sys.argv[12])
min_v8_js_pct = float(sys.argv[13])
min_css_pct = float(sys.argv[14])
min_api_parity_pct = float(sys.argv[15])
json_out = sys.argv[16] == "1"
out_path = sys.argv[17]
summary_md = sys.argv[18]

crates_order = [
    ("mudroom-core", "library"),
    ("mudroom-io", "library"),
    ("mudroom-catalog", "library"),
    ("mudroom-ui-core", "library_ui"),
    ("mudroom-server", "server"),
    ("mudroom-cli", "cli"),
    ("mudroom-desktop", "desktop"),
]

per_crate = {
    name: {"layer": layer, "lines_covered": 0, "lines_total": 0, "regions_covered": 0, "regions_total": 0, "functions_covered": 0, "functions_total": 0}
    for name, layer in crates_order
}

if raw_cov_path.is_file():
    raw = json.loads(raw_cov_path.read_text(encoding="utf-8"))
    for item in raw.get("data", []):
        for f in item.get("files", []):
            fp = f.get("filename", "").replace("\\", "/")
            for cname, _ in crates_order:
                marker = f"/crates/{cname}/src/"
                if marker in fp or fp.startswith(f"crates/{cname}/src/"):
                    s = f.get("summary", {})
                    for metric, key in (("lines", "lines"), ("regions", "regions"), ("functions", "functions")):
                        mobj = s.get(metric, {})
                        per_crate[cname][f"{key}_covered"] += int(mobj.get("covered", 0))
                        per_crate[cname][f"{key}_total"] += int(mobj.get("count", 0))
                    break

def pct(cov: int, tot: int) -> float:
    return round((100.0 * cov / tot), 2) if tot > 0 else 0.0

for cname, st in per_crate.items():
    st["line_pct"] = pct(st["lines_covered"], st["lines_total"])
    st["region_pct"] = pct(st["regions_covered"], st["regions_total"])
    st["function_pct"] = pct(st["functions_covered"], st["functions_total"])

lib_cov = sum(per_crate[c]["lines_covered"] for c in ("mudroom-core", "mudroom-io", "mudroom-catalog", "mudroom-ui-core"))
lib_tot = sum(per_crate[c]["lines_total"] for c in ("mudroom-core", "mudroom-io", "mudroom-catalog", "mudroom-ui-core"))
ws_cov = sum(st["lines_covered"] for st in per_crate.values())
ws_tot = sum(st["lines_total"] for st in per_crate.values())

lib_pct = pct(lib_cov, lib_tot)
cli_pct = per_crate["mudroom-cli"]["line_pct"]
ui_rust_pct = per_crate["mudroom-ui-core"]["line_pct"]
ws_pct = pct(ws_cov, ws_tot)

cli_surface = json.loads(cli_surf_path.read_text(encoding="utf-8")) if cli_surf_path.is_file() else None
ui_cdp = json.loads(ui_cdp_path.read_text(encoding="utf-8")) if ui_cdp_path.is_file() else None
api_matrix = json.loads(api_matrix_path.read_text(encoding="utf-8")) if api_matrix_path.is_file() else None

failures: list[str] = []
if check_ratchet:
    if raw_cov_path.is_file():
        if ws_pct + 1e-9 < min_line_pct:
            failures.append(f"workspace line coverage {ws_pct:.2f}% < min {min_line_pct:.2f}%")
        if lib_pct + 1e-9 < min_lib_pct:
            failures.append(f"library crates line coverage {lib_pct:.2f}% < min {min_lib_pct:.2f}%")
        if cli_pct + 1e-9 < min_cli_pct:
            failures.append(f"CLI line coverage {cli_pct:.2f}% < min {min_cli_pct:.2f}%")
        if ui_rust_pct + 1e-9 < min_ui_pct:
            failures.append(f"UI-core line coverage {ui_rust_pct:.2f}% < min {min_ui_pct:.2f}%")
    if cli_surface is not None and float(cli_surface["pct"]) + 1e-9 < min_cli_surf_pct:
        failures.append(f"CLI subcommand surface {cli_surface['pct']}% < min {min_cli_surf_pct:.2f}%")
    if ui_cdp is not None:
        if ui_cdp.get("status") == "passed":
            if float(ui_cdp["v8_js_pct"]) + 1e-9 < min_v8_js_pct:
                failures.append(f"UI V8 JS coverage {ui_cdp['v8_js_pct']}% < min {min_v8_js_pct:.2f}%")
            if float(ui_cdp["css_pct"]) + 1e-9 < min_css_pct:
                failures.append(f"UI CSS coverage {ui_cdp['css_pct']}% < min {min_css_pct:.2f}%")
        elif min_v8_js_pct > 0.0 or min_css_pct > 0.0:
            failures.append(
                f"UI Chrome CDP coverage not run ({ui_cdp.get('status')}: {ui_cdp.get('reason', '')}) "
                f"with min thresholds (v8_js={min_v8_js_pct:.2f}%, css={min_css_pct:.2f}%)"
            )
    if api_matrix is not None:
        if float(api_matrix.get("parity_pct", 0.0)) + 1e-9 < min_api_parity_pct:
            failures.append(
                f"API parity matrix {api_matrix.get('parity_pct', 0.0):.2f}% < min {min_api_parity_pct:.2f}%"
            )
        if api_matrix.get("status") != "passed":
            am_failures = api_matrix.get("failures") or []
            if not am_failures:
                failures.append(f"API parity matrix failed with status {api_matrix.get('status')!r}")
            for am_fail in am_failures:
                if am_fail not in failures:
                    failures.append(f"API parity: {am_fail}")

report = {
    "schema": "mudroom.coverage@v1",
    "status": "failed" if failures else "passed",
    "rust_backend": cov_backend,
    "layers": {
        "library": {
            "crates": {c: per_crate[c] for c in ("mudroom-core", "mudroom-io", "mudroom-catalog", "mudroom-ui-core")},
            "lines_covered": lib_cov,
            "lines_total": lib_tot,
            "line_pct": lib_pct,
        },
        "cli": {
            "crate": per_crate["mudroom-cli"],
            "surface": cli_surface,
        },
        "ui": {
            "crate": per_crate["mudroom-ui-core"],
            "cdp": ui_cdp,
        },
        "api_matrix": api_matrix,
    },
    "workspace_production": {
        "lines_covered": ws_cov,
        "lines_total": ws_tot,
        "line_pct": ws_pct,
    },
    "thresholds": {
        "COVERAGE_MIN_LINE_PCT": min_line_pct,
        "COVERAGE_MIN_LIB_PCT": min_lib_pct,
        "COVERAGE_MIN_CLI_PCT": min_cli_pct,
        "COVERAGE_MIN_UI_PCT": min_ui_pct,
        "COVERAGE_MIN_CLI_SURFACE_PCT": min_cli_surf_pct,
        "COVERAGE_MIN_V8_JS_PCT": min_v8_js_pct,
        "COVERAGE_MIN_CSS_PCT": min_css_pct,
        "API_PARITY_MIN_PCT": min_api_parity_pct,
    },
    "failures": failures,
}

md_lines = [
    "### Mudroom Multi-Layer Coverage Report",
    "",
    "| Layer / Target | Covered / Total | Line / Byte % | Functions % | Regions % |",
    "|---|---:|---:|---:|---:|",
]
for cname, _ in crates_order:
    st = per_crate[cname]
    md_lines.append(
        f"| `{cname}` | {st['lines_covered']}/{st['lines_total']} | {st['line_pct']:.2f}% | "
        f"{st['function_pct']:.2f}% | {st['region_pct']:.2f}% |"
    )
md_lines.append(
    f"| **Library Aggregate** | {lib_cov}/{lib_tot} | **{lib_pct:.2f}%** | - | - |"
)
md_lines.append(
    f"| **Workspace Production** | {ws_cov}/{ws_tot} | **{ws_pct:.2f}%** | - | - |"
)
if cli_surface is not None:
    md_lines.append(
        f"| CLI Surface (`mud --help`) | {cli_surface['subcommands_exercised']}/{cli_surface['subcommands_total']} | {cli_surface['pct']:.1f}% | - | - |"
    )
if ui_cdp is not None:
    if ui_cdp.get("status") == "passed":
        md_lines.append(
            f"| UI Chrome CDP V8 JS (`{ui_cdp.get('ui_dir','')}`) | {ui_cdp['v8_js_bytes_covered']}/{ui_cdp['v8_js_bytes_total']} B | {ui_cdp['v8_js_pct']:.2f}% | - | - |"
        )
        md_lines.append(
            f"| UI Chrome CDP CSS (`{ui_cdp.get('ui_dir','')}`) | {ui_cdp['css_bytes_covered']}/{ui_cdp['css_bytes_total']} B | {ui_cdp['css_pct']:.2f}% | - | - |"
        )
    else:
        md_lines.append(f"| UI Chrome CDP | - | {ui_cdp.get('status')} ({ui_cdp.get('reason','')}) | - | - |")
if api_matrix is not None:
    md_lines.append(
        f"| Host API Parity Matrix (`{api_matrix.get('js_runtime', 'rust')}`) | {api_matrix.get('cells_passed', 0)}/{api_matrix.get('cells_total', 0)} | {api_matrix.get('parity_pct', 0.0):.2f}% | - | - |"
    )

md_lines.append("")
md_lines.append(f"**Status:** `{report['status']}` (`backend`: `{cov_backend}`)")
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
else:
    print(md_text)

if failures:
    for f in failures:
        print(f"  ✗ Coverage ratchet failed: {f}", file=sys.stderr)
    sys.exit(1)
PY

echo "  ✓ Multi-layer coverage passed"
