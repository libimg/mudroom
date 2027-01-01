#!/usr/bin/env bash
# Hermetic automated tests for root install.sh and InstallReceipt parity with mud upgrade.
set -euo pipefail
export PYTHONDONTWRITEBYTECODE=1

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
ROOT="$(cd "${SCRIPT_DIR}/.." && pwd)"
INSTALL_SH="${ROOT}/install.sh"

# shellcheck source=_cargo_env.sh
source "${SCRIPT_DIR}/_cargo_env.sh"

TMP_BASE="${TEST_TMPDIR:-${TMPDIR:-/tmp}}"
mkdir -p "${TMP_BASE}"
TMP_ROOT="$(mktemp -d "${TMP_BASE}/mudroom_test_install.XXXXXX")"

SERVER_PID=""
cleanup() {
  if [[ -n "${SERVER_PID}" ]]; then
    kill "${SERVER_PID}" 2>/dev/null || true
    wait "${SERVER_PID}" 2>/dev/null || true
  fi
  rm -rf "${TMP_ROOT}"
}
trap cleanup EXIT

PASS_COUNT=0
pass() {
  PASS_COUNT=$((PASS_COUNT + 1))
  printf '  ✓ %s\n' "$1"
}

fail() {
  printf '  ✗ FAIL: %s\n' "$1" >&2
  exit 1
}

assert_contains() {
  local label="$1" needle="$2" haystack="$3"
  if [[ "${haystack}" != *"${needle}"* ]]; then
    fail "${label}: missing '${needle}' in:\n${haystack}"
  fi
}

detect_host_target() {
  local os arch
  os="$(uname -s)"
  arch="$(uname -m)"
  case "${os}:${arch}" in
    Linux:x86_64|Linux:amd64) printf 'x86_64-unknown-linux-gnu\n' ;;
    Linux:aarch64|Linux:arm64) printf 'aarch64-unknown-linux-gnu\n' ;;
    Darwin:x86_64)
      if command -v sysctl >/dev/null 2>&1 && [[ "$(sysctl -in sysctl.proc_translated 2>/dev/null || echo 0)" == "1" ]]; then
        printf 'aarch64-apple-darwin\n'
      else
        printf 'x86_64-apple-darwin\n'
      fi
      ;;
    Darwin:arm64|Darwin:aarch64) printf 'aarch64-apple-darwin\n' ;;
    *) fail "unsupported test host ${os}:${arch}" ;;
  esac
}

ensure_msrv_toolchain() {
  if [[ -n "${RUSTUP_TOOLCHAIN:-}" ]]; then
    return 0
  fi
  if command -v rustc >/dev/null 2>&1; then
    local ver maj min
    ver="$(rustc --version 2>/dev/null | awk '{print $2}')"
    maj="${ver%%.*}"
    min="${ver#*.}"
    min="${min%%.*}"
    if [[ "${maj:-0}" -gt 1 || ( "${maj:-0}" -eq 1 && "${min:-0}" -ge 95 ) ]]; then
      return 0
    fi
  fi
  if command -v rustup >/dev/null 2>&1; then
    local cand
    cand="$(rustup toolchain list 2>/dev/null | awk '{print $1}' | grep -E '^1\.(9[5-9]|[1-9][0-9]{2,})\.' | sort -V | tail -n 1 || true)"
    if [[ -n "${cand}" ]]; then
      export RUSTUP_TOOLCHAIN="${cand}"
    fi
  fi
}

resolve_real_mud_bin() {
  if [[ -n "${MUD_TEST_BIN:-}" && -x "${MUD_TEST_BIN}" ]]; then
    printf '%s\n' "${MUD_TEST_BIN}"
    return 0
  fi
  ensure_msrv_toolchain
  scope_cargo_target_dir "${ROOT}"
  local lock_flag=() offline_flag=()
  [[ -f "${ROOT}/Cargo.lock" ]] && lock_flag=(--locked)
  [[ "${CARGO_OFFLINE:-0}" == "1" ]] && offline_flag=(--offline)
  (
    cd "${ROOT}"
    cargo build -q ${offline_flag[@]+"${offline_flag[@]}"} ${lock_flag[@]+"${lock_flag[@]}"} -p mudroom-cli --bin mud
  ) >&2
  local td="${CARGO_TARGET_DIR:-${ROOT}/target}"
  local bin="${td}/debug/mud"
  [[ -x "${bin}" ]] || fail "expected built mud binary at ${bin}"
  printf '%s\n' "${bin}"
}

echo "=== [Stage 2: Installer] Testing install.sh ==="

# 1. POSIX syntax checks
sh -n "${INSTALL_SH}"
if command -v dash >/dev/null 2>&1; then
  dash -n "${INSTALL_SH}"
fi
pass "POSIX sh/dash syntax check on install.sh"

# 2. --dry-run (--release and --head) & CLI validation
DRY_HOME="${TMP_ROOT}/dry_home"
DRY_XDG="${TMP_ROOT}/dry_xdg"
mkdir -p "${DRY_HOME}" "${DRY_XDG}"

DRY_REL_OUT="$(env -u MUDROOM_CHANNEL -u MUDROOM_VERSION -u MUDROOM_INSTALL_DIR -u MUDROOM_SRC_DIR \
  HOME="${DRY_HOME}" XDG_DATA_HOME="${DRY_XDG}" \
  sh "${INSTALL_SH}" --dry-run --release --dir "${DRY_HOME}/.local/bin")"
assert_contains "dry-run release channel" "Channel: release" "${DRY_REL_OUT}"
assert_contains "dry-run release dest" "${DRY_HOME}/.local/bin/mud" "${DRY_REL_OUT}"
assert_contains "dry-run release receipt" "${DRY_XDG}/mudroom/install.json" "${DRY_REL_OUT}"
[[ ! -e "${DRY_HOME}/.local" ]] || fail "--dry-run --release must not create ${DRY_HOME}/.local"
[[ ! -e "${DRY_XDG}/mudroom" ]] || fail "--dry-run --release must not create ${DRY_XDG}/mudroom"

DRY_HEAD_OUT="$(env -u MUDROOM_CHANNEL -u MUDROOM_VERSION -u MUDROOM_INSTALL_DIR -u MUDROOM_SRC_DIR \
  HOME="${DRY_HOME}" XDG_DATA_HOME="${DRY_XDG}" \
  sh "${INSTALL_SH}" --dry-run --head --src-dir "${DRY_XDG}/mudroom/src")"
assert_contains "dry-run head channel" "Channel: head" "${DRY_HEAD_OUT}"
assert_contains "dry-run head build" "cargo build --locked --release -p mudroom-cli --bin mud" "${DRY_HEAD_OUT}"
[[ ! -e "${DRY_HOME}/.local" ]] || fail "--dry-run --head must not create ${DRY_HOME}/.local"
[[ ! -e "${DRY_XDG}/mudroom" ]] || fail "--dry-run --head must not create ${DRY_XDG}/mudroom"

DRY_REL_OVERRIDE="$(env -u MUDROOM_VERSION -u MUDROOM_INSTALL_DIR -u MUDROOM_SRC_DIR \
  MUDROOM_CHANNEL=head HOME="${DRY_HOME}" XDG_DATA_HOME="${DRY_XDG}" \
  sh "${INSTALL_SH}" --dry-run --release --dir "${DRY_HOME}/.local/bin")"
assert_contains "env channel overridden by --release" "Channel: release" "${DRY_REL_OVERRIDE}"

if sh "${INSTALL_SH}" --release --head --dry-run >/dev/null 2>&1; then
  fail "--release and --head together must fail"
fi
if sh "${INSTALL_SH}" --head --version v0.1.0 --dry-run >/dev/null 2>&1; then
  fail "--head and --version together must fail"
fi
if sh "${INSTALL_SH}" --release-base-url "http://example.com/releases" --dry-run >/dev/null 2>&1; then
  fail "non-loopback http:// --release-base-url must fail"
fi
pass "--dry-run (--release & --head) leaves filesystem untouched and rejects invalid flags"

# 3. Build real mud binary & stage release / tamper / symlink / traversal archives
REAL_MUD="$(resolve_real_mud_bin)"
TARGET="$(detect_host_target)"
TAG="v0.1.0"
ASSET="mud-${TAG}-${TARGET}.tar.gz"

SRV_ROOT="${TMP_ROOT}/mock_http"
mkdir -p "${SRV_ROOT}/good/download/${TAG}" "${SRV_ROOT}/tamper/download/${TAG}" \
  "${SRV_ROOT}/symlink/download/${TAG}" "${SRV_ROOT}/traversal/download/${TAG}"

python3 - "${SRV_ROOT}" "${TAG}" "${TARGET}" "${ASSET}" <<'PY'
import hashlib, io, pathlib, sys, tarfile

srv_root = pathlib.Path(sys.argv[1])
tag, target, asset = sys.argv[2], sys.argv[3], sys.argv[4]
pkg = f"mud-{tag}-{target}"

def write_sha(directory: pathlib.Path, data: bytes, override_hex: str | None = None) -> None:
    digest = override_hex or hashlib.sha256(data).hexdigest()
    (directory / f"{asset}.sha256").write_text(f"{digest}  {asset}\n", encoding="utf-8")

def build_tar(members: list[tuple[tarfile.TarInfo, bytes | None]]) -> bytes:
    buf = io.BytesIO()
    with tarfile.open(fileobj=buf, mode="w:gz", format=tarfile.USTAR_FORMAT) as tf:
        for info, payload in members:
            tf.addfile(info, io.BytesIO(payload) if payload is not None else None)
    return buf.getvalue()

# Good archive (bin/mud + share/mudroom/web bundle)
good_bin = b'#!/bin/sh\nprintf "mud 0.1.0\\n"\n'
ti = tarfile.TarInfo(f"{pkg}/bin/mud")
ti.mode = 0o755
ti.size = len(good_bin)

web_files = {
    f"{pkg}/share/mudroom/web/index.html": b"<!doctype html><html><body>Mudroom</body></html>\n",
    f"{pkg}/share/mudroom/web/styles.css": b"body { margin: 0; }\n",
    f"{pkg}/share/mudroom/web/src/app.js": b"export const boot = () => {};\n",
    f"{pkg}/share/mudroom/web/manifest.webmanifest": b'{"name":"Mudroom","short_name":"Mudroom"}\n',
    f"{pkg}/share/mudroom/web/sw.js": b"const CACHE_NAME = 'mudroom-web-shell-0123456789abcdef';\n",
}
members = [(ti, good_bin)]
for rel, payload in web_files.items():
    p_info = tarfile.TarInfo(rel)
    p_info.mode = 0o644
    p_info.size = len(payload)
    members.append((p_info, payload))
good_tar = build_tar(members)
good_dir = srv_root / "good" / "download" / tag
(good_dir / asset).write_bytes(good_tar)
write_sha(good_dir, good_tar)

# Tamper archive (valid tar, mismatched .sha256)
tamper_bin = b'#!/bin/sh\nprintf "mud 9.9.9-tamper\\n"\n'
ti_t = tarfile.TarInfo(f"{pkg}/bin/mud")
ti_t.mode = 0o755
ti_t.size = len(tamper_bin)
tamper_tar = build_tar([(ti_t, tamper_bin)])
tamper_dir = srv_root / "tamper" / "download" / tag
(tamper_dir / asset).write_bytes(tamper_tar)
write_sha(tamper_dir, tamper_tar, override_hex="0" * 64)

# Symlink archive (valid sha256, contains symlink)
ti_s = tarfile.TarInfo(f"{pkg}/bin/mud")
ti_s.type = tarfile.SYMTYPE
ti_s.linkname = "/bin/sh"
sym_tar = build_tar([(ti_s, None)])
sym_dir = srv_root / "symlink" / "download" / tag
(sym_dir / asset).write_bytes(sym_tar)
write_sha(sym_dir, sym_tar)

# Traversal archive (valid sha256, contains ../evil)
ti_tr = tarfile.TarInfo("../evil")
ti_tr.mode = 0o755
ti_tr.size = len(good_bin)
trav_tar = build_tar([(ti_tr, good_bin)])
trav_dir = srv_root / "traversal" / "download" / tag
(trav_dir / asset).write_bytes(trav_tar)
write_sha(trav_dir, trav_tar)
PY

AUTH_LOG="${TMP_ROOT}/auth_headers.log"
PORT_FILE="${TMP_ROOT}/http.port"
python3 - "${SRV_ROOT}" "${PORT_FILE}" "${AUTH_LOG}" "${TAG}" <<'PY' &
import functools, http.server, pathlib, sys

srv_root = pathlib.Path(sys.argv[1])
port_file = pathlib.Path(sys.argv[2])
auth_log = pathlib.Path(sys.argv[3])
tag = sys.argv[4]

class Handler(http.server.SimpleHTTPRequestHandler):
    def log_message(self, format, *args):
        return

    def do_GET(self):
        auth = self.headers.get("Authorization")
        if auth:
            with auth_log.open("a", encoding="utf-8") as fh:
                fh.write(f"{self.path} {auth}\n")
        parts = self.path.lstrip("/").split("/", 1)
        if len(parts) == 2 and parts[1] == "latest":
            self.send_response(302)
            self.send_header("Location", f"/{parts[0]}/releases/tag/{tag}")
            self.end_headers()
            return
        super().do_GET()

handler = functools.partial(Handler, directory=str(srv_root))
httpd = http.server.ThreadingHTTPServer(("127.0.0.1", 0), handler)
port_file.write_text(str(httpd.server_address[1]), encoding="ascii")
httpd.serve_forever()
PY
SERVER_PID=$!

for _ in $(seq 1 50); do
  [[ -s "${PORT_FILE}" ]] && break
  sleep 0.05
done
[[ -s "${PORT_FILE}" ]] || fail "mock HTTP server failed to start"
HTTP_PORT="$(cat "${PORT_FILE}")"

# 4. E2E --release install via pipe + GITHUB_TOKEN non-leak + PATH idempotence + mud upgrade --status --json
REL_HOME="${TMP_ROOT}/rel_home"
REL_XDG="${TMP_ROOT}/rel_xdg"
REL_BIN="${REL_HOME}/.local/bin"
mkdir -p "${REL_HOME}" "${REL_XDG}"

cat "${INSTALL_SH}" | env -u MUDROOM_CHANNEL -u MUDROOM_VERSION -u MUDROOM_INSTALL_DIR -u MUDROOM_SRC_DIR \
  HOME="${REL_HOME}" XDG_DATA_HOME="${REL_XDG}" SHELL=/bin/bash \
  GITHUB_TOKEN="ghp_test_token_must_not_leak" \
  sh -s -- --release-base-url "http://127.0.0.1:${HTTP_PORT}/good" --dir "${REL_BIN}" --yes

[[ -x "${REL_BIN}/mud" && ! -L "${REL_BIN}/mud" ]] || fail "installed mud binary missing or symlink"
[[ "$("${REL_BIN}/mud" --version)" == "mud 0.1.0" ]] || fail "unexpected installed mud --version"
REL_WEB="${REL_HOME}/.local/share/mudroom/web"
[[ -f "${REL_WEB}/index.html" && ! -L "${REL_WEB}/index.html" ]] || fail "installed Web UI index.html missing or symlink"
[[ -f "${REL_WEB}/src/app.js" && ! -L "${REL_WEB}/src/app.js" ]] || fail "installed Web UI src/app.js missing or symlink"
[[ -f "${REL_WEB}/manifest.webmanifest" && ! -L "${REL_WEB}/manifest.webmanifest" ]] || fail "installed Web UI manifest.webmanifest missing or symlink"
[[ -f "${REL_WEB}/sw.js" && ! -L "${REL_WEB}/sw.js" ]] || fail "installed Web UI sw.js missing or symlink"
[[ ! -s "${AUTH_LOG}" ]] || fail "GITHUB_TOKEN leaked to non-GitHub --release-base-url: $(cat "${AUTH_LOG}")"

# Re-run to verify PATH block idempotence
cat "${INSTALL_SH}" | env -u MUDROOM_CHANNEL -u MUDROOM_VERSION -u MUDROOM_INSTALL_DIR -u MUDROOM_SRC_DIR \
  HOME="${REL_HOME}" XDG_DATA_HOME="${REL_XDG}" SHELL=/bin/bash \
  sh -s -- --release-base-url "http://127.0.0.1:${HTTP_PORT}/good" --dir "${REL_BIN}" --yes

PROFILE_FILE="${REL_HOME}/.bashrc"
if [[ "$(uname -s)" == "Darwin" ]]; then
  PROFILE_FILE="${REL_HOME}/.bash_profile"
fi
BASHRC_COUNT="$(grep -cF '# >>> mudroom >>>' "${PROFILE_FILE}")"
[[ "${BASHRC_COUNT}" == "1" ]] || fail "expected 1 mudroom PATH block in ${PROFILE_FILE}, got ${BASHRC_COUNT}"

STATUS_JSON="$(HOME="${REL_HOME}" XDG_DATA_HOME="${REL_XDG}" "${REAL_MUD}" upgrade --status --json --dir "${REL_BIN}")"
python3 - "${STATUS_JSON}" "${REL_BIN}" "${TAG}" <<'PY'
import json, os, sys
rep = json.loads(sys.argv[1])
install_dir = os.path.realpath(sys.argv[2])
tag = sys.argv[3]
assert rep["ok"] is True, rep
assert rep["active_channel"] == "release", rep
assert rep["binary_exists"] is True, rep
rcpt = rep["receipt"]
assert rcpt["schema_version"] == 1, rcpt
assert rcpt["channel"] == "release", rcpt
assert rcpt["version"] == tag, rcpt
assert os.path.realpath(rcpt["install_dir"]) == install_dir, rcpt
PY
pass "E2E --release install, GITHUB_TOKEN host-gating, PATH idempotence, and mud upgrade --status --json"

# 4b. Verify custom github.com --release-base-url does NOT hit libimg/mudroom API or attach --config auth
CUSTOM_GH_SHIM="${TMP_ROOT}/gh_curl_shim"
CUSTOM_GH_LOG="${TMP_ROOT}/gh_curl.log"
CUSTOM_GH_HOME="${TMP_ROOT}/gh_home"
CUSTOM_GH_XDG="${TMP_ROOT}/gh_xdg"
CUSTOM_GH_BIN="${CUSTOM_GH_HOME}/.local/bin"
mkdir -p "${CUSTOM_GH_SHIM}" "${CUSTOM_GH_HOME}" "${CUSTOM_GH_XDG}"
cat > "${CUSTOM_GH_SHIM}/curl" <<'SHIM'
#!/bin/sh
set -eu
out=""
write_code=0
url=""
saw_config=0
while [ $# -gt 0 ]; do
  case "$1" in
    -o) out="$2"; shift 2 ;;
    -w) write_code=1; shift 2 ;;
    --config) saw_config=1; shift 2 ;;
    -D|-H) shift 2 ;;
    --proto-redir) shift 2 ;;
    -sS|-sSL|-fsSL) shift ;;
    http://*|https://*) url="$1"; shift ;;
    *) shift ;;
  esac
done
printf '%s config=%s\n' "${url}" "${saw_config}" >> "${CUSTOM_GH_LOG}"
case "${url}" in
  https://github.com/other/mudroom/releases/latest)
    printf 'HTTP/1.1 200 OK\r\n' >/dev/null
    printf '{"tag_name":"v0.1.0"}\n' > "${out}"
    [ "${write_code}" = "1" ] && printf '200'
    ;;
  https://github.com/other/mudroom/releases/download/v0.1.0/*.sha256)
    cp "${GOOD_SHA_SRC}" "${out}"
    [ "${write_code}" = "1" ] && printf '200'
    ;;
  https://github.com/other/mudroom/releases/download/v0.1.0/*.tar.gz)
    cp "${GOOD_TAR_SRC}" "${out}"
    [ "${write_code}" = "1" ] && printf '200'
    ;;
  *)
    printf 'unexpected URL: %s\n' "${url}" >&2
    exit 1
    ;;
esac
SHIM
chmod 0755 "${CUSTOM_GH_SHIM}/curl"
GOOD_TAR_SRC="${SRV_ROOT}/good/download/${TAG}/${ASSET}" \
GOOD_SHA_SRC="${SRV_ROOT}/good/download/${TAG}/${ASSET}.sha256" \
CUSTOM_GH_LOG="${CUSTOM_GH_LOG}" \
PATH="${CUSTOM_GH_SHIM}:${PATH}" \
HOME="${CUSTOM_GH_HOME}" XDG_DATA_HOME="${CUSTOM_GH_XDG}" \
GITHUB_TOKEN="ghp_test_token_must_not_leak" \
sh "${INSTALL_SH}" --release-base-url "https://github.com/other/mudroom/releases" --dir "${CUSTOM_GH_BIN}" --no-modify-path --yes
if grep -q 'api\.github\.com/repos/libimg/mudroom' "${CUSTOM_GH_LOG}"; then
  fail "custom github.com --release-base-url queried default libimg/mudroom API: $(cat "${CUSTOM_GH_LOG}")"
fi
if grep -q 'config=1' "${CUSTOM_GH_LOG}"; then
  fail "GITHUB_TOKEN curl config attached to non-default github.com --release-base-url: $(cat "${CUSTOM_GH_LOG}")"
fi
assert_contains "custom github.com mirror fetched" "https://github.com/other/mudroom/releases/download/${TAG}/${ASSET}" "$(cat "${CUSTOM_GH_LOG}")"
pass "custom github.com --release-base-url respects mirror URL and never sends GITHUB_TOKEN"

# 5. Negative tests: .sha256 mismatch, symlink tar, path traversal tar
set +e
TAMPER_OUT="$(HOME="${REL_HOME}" XDG_DATA_HOME="${REL_XDG}" \
  sh "${INSTALL_SH}" --release-base-url "http://127.0.0.1:${HTTP_PORT}/tamper" --dir "${REL_BIN}" --no-modify-path --yes 2>&1)"
TAMPER_RC=$?
set -e
[[ "${TAMPER_RC}" -ne 0 ]] || fail ".sha256 mismatch must fail"
assert_contains "sha256 mismatch error" "SHA-256 checksum mismatch" "${TAMPER_OUT}"
[[ "$("${REL_BIN}/mud" --version)" == "mud 0.1.0" ]] || fail "existing mud must remain intact on sha256 failure"

set +e
SYM_OUT="$(HOME="${REL_HOME}" XDG_DATA_HOME="${REL_XDG}" \
  sh "${INSTALL_SH}" --release-base-url "http://127.0.0.1:${HTTP_PORT}/symlink" --dir "${REL_BIN}" --no-modify-path --yes 2>&1)"
SYM_RC=$?
set -e
[[ "${SYM_RC}" -ne 0 ]] || fail "symlink tar must fail"
assert_contains "symlink tar rejection" "non-regular" "${SYM_OUT}"

set +e
TRAV_OUT="$(HOME="${REL_HOME}" XDG_DATA_HOME="${REL_XDG}" \
  sh "${INSTALL_SH}" --release-base-url "http://127.0.0.1:${HTTP_PORT}/traversal" --dir "${REL_BIN}" --no-modify-path --yes 2>&1)"
TRAV_RC=$?
set -e
[[ "${TRAV_RC}" -ne 0 ]] || fail "path traversal tar must fail"
assert_contains "traversal tar rejection" "path-traversal" "${TRAV_OUT}"

# Symlinked destination share/mudroom/web must fail closed and roll back bin/mud (P1.2).
SYM_WEB_HOME="${TMP_ROOT}/sym_web_home"
SYM_WEB_XDG="${TMP_ROOT}/sym_web_xdg"
SYM_WEB_BIN="${SYM_WEB_HOME}/.local/bin"
SYM_WEB_SHARE="${SYM_WEB_HOME}/.local/share/mudroom"
mkdir -p "${SYM_WEB_BIN}" "${SYM_WEB_XDG}" "${SYM_WEB_SHARE}"
printf '#!/bin/sh\nprintf "mud 0.0.9-prev\\n"\n' > "${SYM_WEB_BIN}/mud"
chmod 0755 "${SYM_WEB_BIN}/mud"
ln -s /tmp "${SYM_WEB_SHARE}/web"
set +e
SYM_WEB_OUT="$(HOME="${SYM_WEB_HOME}" XDG_DATA_HOME="${SYM_WEB_XDG}" \
  sh "${INSTALL_SH}" --release-base-url "http://127.0.0.1:${HTTP_PORT}/good" --dir "${SYM_WEB_BIN}" --no-modify-path --yes 2>&1)"
SYM_WEB_RC=$?
set -e
[[ "${SYM_WEB_RC}" -ne 0 ]] || fail "symlinked share/mudroom/web must fail"
assert_contains "symlinked web rollback" "rolled back mud binary" "${SYM_WEB_OUT}"
[[ "$("${SYM_WEB_BIN}/mud" --version)" == "mud 0.0.9-prev" ]] || fail "previous mud binary not rolled back after Web UI failure"
pass "fail-closed rejection of .sha256 mismatch, symlink tar, path-traversal tar, and Web UI failure rollback"

# 6. Local file:// git --head --dry-run, clone/checkout, fast-forward update, and mud upgrade --status --json
REMOTE_GIT="${TMP_ROOT}/remote_repo"
git init -q -b main "${REMOTE_GIT}"
git -C "${REMOTE_GIT}" config user.name "Mudroom Test"
git -C "${REMOTE_GIT}" config user.email "test@example.com"
printf '[workspace]\nmembers = []\n' > "${REMOTE_GIT}/Cargo.toml"
printf 'target/\n' > "${REMOTE_GIT}/.gitignore"
mkdir -p "${REMOTE_GIT}/web/src"
printf '<!doctype html><html><body>Mudroom</body></html>\n' > "${REMOTE_GIT}/web/index.html"
printf 'export const boot = () => {};\n' > "${REMOTE_GIT}/web/src/app.js"
printf "const CACHE_NAME = 'mudroom-web-shell-dev';\nconst keep = k => k.startsWith('mudroom-web-shell-');\n" > "${REMOTE_GIT}/web/sw.js"
git -C "${REMOTE_GIT}" add Cargo.toml .gitignore web/index.html web/src/app.js web/sw.js
git -C "${REMOTE_GIT}" commit -q -m "commit 1"
COMMIT_1="$(git -C "${REMOTE_GIT}" rev-parse HEAD)"

HEAD_HOME="${TMP_ROOT}/head_home"
HEAD_XDG="${TMP_ROOT}/head_xdg"
HEAD_SRC="${HEAD_XDG}/mudroom/src"
HEAD_BIN="${HEAD_HOME}/.local/bin"
SHIM_DIR="${TMP_ROOT}/cargo_shim"
mkdir -p "${HEAD_HOME}" "${HEAD_XDG}" "${SHIM_DIR}"

# Dry-run must not clone
HEAD_DRY="$(HOME="${HEAD_HOME}" XDG_DATA_HOME="${HEAD_XDG}" \
  sh "${INSTALL_SH}" --head --git-url "file://${REMOTE_GIT}" --src-dir "${HEAD_SRC}" --dir "${HEAD_BIN}" --dry-run)"
assert_contains "head dry-run git url" "file://${REMOTE_GIT}" "${HEAD_DRY}"
[[ ! -d "${HEAD_SRC}" ]] || fail "--head --dry-run must not clone ${HEAD_SRC}"

cat > "${SHIM_DIR}/cargo" <<'SHIM'
#!/bin/sh
set -eu
if [ "${1:-}" = "build" ]; then
  case "${MUDROOM_RELEASE_VERSION:-}" in
    0.1.*+g*) ;;
    *) echo "expected MUDROOM_RELEASE_VERSION=0.1.*+g* in cargo build, got '${MUDROOM_RELEASE_VERSION:-}'" >&2; exit 1 ;;
  esac
  case " $* " in
    *" --locked "*);;
    *) echo "missing --locked in cargo build: $*" >&2; exit 1 ;;
  esac
  case " $* " in
    *" --release "*);;
    *) echo "missing --release in cargo build: $*" >&2; exit 1 ;;
  esac
  mkdir -p target/release
  cat > target/release/mud <<'BIN'
#!/bin/sh
printf 'mud 0.1.0\n'
BIN
  chmod 0755 target/release/mud
  exit 0
fi
exit 0
SHIM
cat > "${SHIM_DIR}/rustc" <<'SHIM'
#!/bin/sh
if [ "${1:-}" = "--version" ]; then
  printf 'rustc 1.101.0 (000000000 2026-01-01)\n'
  exit 0
fi
exit 0
SHIM
chmod 0755 "${SHIM_DIR}/cargo" "${SHIM_DIR}/rustc"

env -u CARGO_HOME -u RUSTUP_HOME -u CARGO_TARGET_DIR -u MUDROOM_CHANNEL -u MUDROOM_VERSION -u MUDROOM_INSTALL_DIR -u MUDROOM_SRC_DIR \
  PATH="${SHIM_DIR}:${PATH}" HOME="${HEAD_HOME}" XDG_DATA_HOME="${HEAD_XDG}" \
  sh "${INSTALL_SH}" --head --git-url "file://${REMOTE_GIT}" --src-dir "${HEAD_SRC}" --dir "${HEAD_BIN}" \
  --no-modify-path --skip-deps

[[ -d "${HEAD_SRC}/.git" ]] || fail "--head did not clone ${HEAD_SRC}"
[[ "$(git -C "${HEAD_SRC}" rev-parse HEAD)" == "${COMMIT_1}" ]] || fail "--head checkout commit mismatch"

HEAD_STATUS_1="$(HOME="${HEAD_HOME}" XDG_DATA_HOME="${HEAD_XDG}" "${REAL_MUD}" upgrade --status --json --dir "${HEAD_BIN}")"
python3 - "${HEAD_STATUS_1}" "${HEAD_BIN}" "${HEAD_SRC}" "${COMMIT_1}" <<'PY'
import json, os, sys
rep = json.loads(sys.argv[1])
install_dir = os.path.realpath(sys.argv[2])
src_dir = os.path.realpath(sys.argv[3])
commit = sys.argv[4]
assert rep["ok"] is True, rep
assert rep["active_channel"] == "head", rep
assert rep["src_exists"] is True, rep
rcpt = rep["receipt"]
assert rcpt["schema_version"] == 1, rcpt
assert rcpt["channel"] == "head", rcpt
assert rcpt["version"] == "0.1.0", rcpt
assert rcpt["commit"] == commit, rcpt
assert os.path.realpath(rcpt["install_dir"]) == install_dir, rcpt
assert os.path.realpath(rcpt["src_dir"]) == src_dir, rcpt
PY

# Advance remote repo to commit 2 and verify idempotent fast-forward update
printf '# update\n' > "${REMOTE_GIT}/README.md"
git -C "${REMOTE_GIT}" add README.md
git -C "${REMOTE_GIT}" commit -q -m "commit 2"
COMMIT_2="$(git -C "${REMOTE_GIT}" rev-parse HEAD)"

env -u CARGO_HOME -u RUSTUP_HOME -u CARGO_TARGET_DIR -u MUDROOM_CHANNEL -u MUDROOM_VERSION -u MUDROOM_INSTALL_DIR -u MUDROOM_SRC_DIR \
  PATH="${SHIM_DIR}:${PATH}" HOME="${HEAD_HOME}" XDG_DATA_HOME="${HEAD_XDG}" \
  sh "${INSTALL_SH}" --head --git-url "file://${REMOTE_GIT}" --src-dir "${HEAD_SRC}" --dir "${HEAD_BIN}" \
  --no-modify-path --skip-deps

[[ "$(git -C "${HEAD_SRC}" rev-parse HEAD)" == "${COMMIT_2}" ]] || fail "--head did not fast-forward to commit 2"
python3 - "${HEAD_XDG}/mudroom/install.json" "${COMMIT_2}" "${HEAD_HOME}/.local/share/mudroom/web/sw.js" <<'PY'
import json, pathlib, re, sys
rcpt = json.loads(pathlib.Path(sys.argv[1]).read_text(encoding="utf-8"))
assert rcpt["channel"] == "head" and rcpt["commit"] == sys.argv[2], rcpt
sw_txt = pathlib.Path(sys.argv[3]).read_text(encoding="utf-8")
assert re.search(r"mudroom-web-shell-[0-9a-f]{16}", sw_txt), sw_txt
assert "mudroom-web-shell-dev" not in sw_txt, sw_txt
assert "k.startsWith('mudroom-web-shell-')" in sw_txt, sw_txt
PY
pass "local file:// git --head --dry-run, checkout, fast-forward update, and mud upgrade --status --json"

echo "  ✓ All ${PASS_COUNT} installer checks passed"
