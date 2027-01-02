#!/usr/bin/env bash
# End-to-end headless Chrome CDP UI verification + V8 JS/CSS coverage for `web/` via test-only `ui_e2e_harness`
set -euo pipefail
export PYTHONDONTWRITEBYTECODE=1

ROOT=""
WEB_DIR_OVERRIDE=""
MUD_BIN="${MUD_TEST_BIN:-}"
HARNESS_BIN="${UI_E2E_HARNESS_BIN:-}"
JSON_OUT="${E2E_COVERAGE_JSON:-}"
SCREENSHOT_DIR=""
SKIP_IF_NO_CHROME=0

usage() {
  cat <<'EOF'
Usage: verifiers/test_ui_e2e.sh [--root <DIR>] [--web-dir <DIR>] [--mud-bin <PATH>] [--harness-bin <PATH>] [--json <PATH>] [--save-screenshots <DIR>] [--skip-if-no-chrome] [-h|--help]

Boots the test-only `mudroom-server` `ui_e2e_harness` over an isolated temporary SQLite Library with PNG fixtures,
drives headless Chrome via raw CDP WebSockets across all 6 desktop & mobile views,
verifies < 90 KB initial payload + reload persistence + zero PWA/auth dead code + zero errors,
and collects V8 JS + CSS coverage metrics.
EOF
}

while [ "$#" -gt 0 ]; do
  case "$1" in
    --root)
      ROOT="${2:-}"
      shift 2
      ;;
    --web-dir)
      WEB_DIR_OVERRIDE="${2:-}"
      shift 2
      ;;
    --mud-bin)
      MUD_BIN="${2:-}"
      shift 2
      ;;
    --harness-bin)
      HARNESS_BIN="${2:-}"
      shift 2
      ;;
    --json)
      JSON_OUT="${2:-}"
      shift 2
      ;;
    --save-screenshots)
      SCREENSHOT_DIR="${2:-}"
      shift 2
      ;;
    --skip-if-no-chrome)
      SKIP_IF_NO_CHROME=1
      shift
      ;;
    -h|--help)
      usage
      exit 0
      ;;
    *)
      echo "Unknown option: $1" >&2
      usage >&2
      exit 2
      ;;
  esac
done

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
if [ -z "$ROOT" ]; then
  ROOT="$(cd "$SCRIPT_DIR/.." && pwd)"
fi

CHROME_BIN=""
for candidate in /opt/google/chrome/chrome /usr/bin/google-chrome /usr/bin/chromium /usr/bin/chromium-browser; do
  if [ -x "$candidate" ]; then
    CHROME_BIN="$candidate"
    break
  fi
done
if [ -z "$CHROME_BIN" ] && command -v google-chrome >/dev/null 2>&1; then
  CHROME_BIN="$(command -v google-chrome)"
fi
if [ -z "$CHROME_BIN" ]; then
  if [ "$SKIP_IF_NO_CHROME" = "1" ]; then
    echo "WARN: Chrome/Chromium not found; skipping UI CDP E2E (--skip-if-no-chrome)" >&2
    exit 0
  fi
  echo "ERROR: Chrome/Chromium binary not found" >&2
  exit 1
fi

if [ -z "$MUD_BIN" ] || [ -z "$HARNESS_BIN" ]; then
  source "$SCRIPT_DIR/_cargo_env.sh"
fi

if [ -z "$MUD_BIN" ]; then
  MUD_BIN="$(
    cargo build --manifest-path "$ROOT/Cargo.toml" -p mudroom-cli --bin mud --message-format=json \
    | python3 -c '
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

if [ ! -x "$MUD_BIN" ]; then
  echo "ERROR: mud binary not executable at $MUD_BIN" >&2
  exit 1
fi

if [ -z "$HARNESS_BIN" ]; then
  HARNESS_BIN="$(
    cargo build --manifest-path "$ROOT/Cargo.toml" -p mudroom-server --example ui_e2e_harness --message-format=json \
    | python3 -c '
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

if [ ! -x "$HARNESS_BIN" ]; then
  echo "ERROR: ui_e2e_harness binary not executable at $HARNESS_BIN" >&2
  exit 1
fi

echo "=== [UI E2E] Chrome=$CHROME_BIN mud=$MUD_BIN harness=$HARNESS_BIN ==="

python3 - "$ROOT" "$MUD_BIN" "$HARNESS_BIN" "$CHROME_BIN" "$JSON_OUT" "${WEB_DIR_OVERRIDE:-$ROOT/web}" "$SCREENSHOT_DIR" <<'PY'
import base64
import binascii
import hashlib
import json
import os
import pathlib
import re
import shutil
import socket
import sqlite3
import struct
import subprocess
import sys
import tempfile
import time
import urllib.error
import urllib.request
import zlib

ROOT = pathlib.Path(sys.argv[1]).resolve()
MUD_BIN = sys.argv[2]
HARNESS_BIN = sys.argv[3]
CHROME_BIN = sys.argv[4]
JSON_OUT = sys.argv[5] or ""
WEB_DIR = pathlib.Path(sys.argv[6]).resolve()
SCREENSHOT_DIR = pathlib.Path(sys.argv[7]).resolve() if sys.argv[7] else None
if SCREENSHOT_DIR:
    SCREENSHOT_DIR.mkdir(parents=True, exist_ok=True)


def make_scenic_png(width: int, height: int, mode: str) -> bytes:
    def chunk(ctype: bytes, data: bytes) -> bytes:
        crc = binascii.crc32(ctype + data) & 0xFFFFFFFF
        return struct.pack("!I", len(data)) + ctype + data + struct.pack("!I", crc)

    rows = bytearray()
    for y in range(height):
        rows.append(0)
        fy = y / max(1, height - 1)
        for x in range(width):
            fx = x / max(1, width - 1)
            if mode == "sunset":
                r = int(235 - 120 * fy + 20 * fx)
                g = int(125 - 70 * fy + 35 * (1 - abs(fx - 0.5)))
                b = int(75 + 110 * (1 - fy) * fx)
                if fy > 0.65:
                    r, g, b = int(35 + 20 * fx), int(42 + 18 * fy), int(58 + 25 * fx)
            elif mode == "portrait":
                r, g, b = int(38 + 30 * fx), int(52 + 40 * (1 - fy)), int(72 + 45 * fy)
                dx, dy = fx - 0.5, fy - 0.42
                if dx * dx + dy * dy < 0.06:
                    r, g, b = 224, 178, 148
                elif dx * dx + (fy - 0.78) * (fy - 0.78) < 0.11:
                    r, g, b = 68, 118, 168
            else:
                r = int(40 + 90 * (1 - fy) + 40 * fx)
                g = int(110 + 90 * fy * (1 - fx * 0.4))
                b = int(85 + 120 * (1 - fy) * (1 - fx * 0.3))
                if fy > 0.58 and abs(fx - 0.5) < 0.28:
                    r, g, b = int(52 + 40 * fx), int(145 + 35 * fy), int(95 + 30 * fx)
            rows.extend((max(0, min(255, r)), max(0, min(255, g)), max(0, min(255, b))))
    ihdr = struct.pack("!IIBBBBB", width, height, 8, 2, 0, 0, 0)
    return (
        b"\x89PNG\r\n\x1a\n"
        + chunk(b"IHDR", ihdr)
        + chunk(b"IDAT", zlib.compress(bytes(rows), level=1))
        + chunk(b"IEND", b"")
    )


def ws_connect(url: str):
    assert url.startswith("ws://")
    rest = url[5:]
    hostport, path = rest.split("/", 1)
    host, port = hostport.split(":")
    s = socket.create_connection((host, int(port)), timeout=15)
    key = base64.b64encode(os.urandom(16)).decode()
    req = (
        f"GET /{path} HTTP/1.1\r\n"
        f"Host: {hostport}\r\n"
        "Upgrade: websocket\r\n"
        "Connection: Upgrade\r\n"
        f"Sec-WebSocket-Key: {key}\r\n"
        "Sec-WebSocket-Version: 13\r\n\r\n"
    )
    s.sendall(req.encode())
    buf = b""
    while b"\r\n\r\n" not in buf:
        chunk = s.recv(4096)
        if not chunk:
            raise RuntimeError("WebSocket handshake closed")
        buf += chunk
    return s


def ws_send(s, text: str):
    data = text.encode("utf-8")
    mask = os.urandom(4)
    header = bytearray([0x81])
    n = len(data)
    if n < 126:
        header.append(0x80 | n)
    elif n < 65536:
        header.append(0x80 | 126)
        header.extend(struct.pack("!H", n))
    else:
        header.append(0x80 | 127)
        header.extend(struct.pack("!Q", n))
    header.extend(mask)
    masked = bytes(b ^ mask[i % 4] for i, b in enumerate(data))
    s.sendall(bytes(header) + masked)


def ws_recv(s) -> str:
    def read_exact(k: int) -> bytes:
        out = b""
        while len(out) < k:
            chunk = s.recv(k - len(out))
            if not chunk:
                raise EOFError("WebSocket closed")
            out += chunk
        return out

    while True:
        b1, b2 = read_exact(2)
        opcode = b1 & 0x0F
        length = b2 & 0x7F
        if length == 126:
            length = struct.unpack("!H", read_exact(2))[0]
        elif length == 127:
            length = struct.unpack("!Q", read_exact(8))[0]
        if b2 & 0x80:
            mask = read_exact(4)
            payload = bytes(b ^ mask[i % 4] for i, b in enumerate(read_exact(length)))
        else:
            payload = read_exact(length)
        if opcode == 0x8:
            raise EOFError("WebSocket close frame")
        if opcode == 0x9:
            # Respond to ping with pong
            pong = bytearray([0x8A, 0x80]) + os.urandom(4)
            s.sendall(bytes(pong))
            continue
        if opcode == 0xA:
            continue
        return payload.decode("utf-8", errors="replace")


class CdpClient:
    def __init__(self, ws_url: str):
        self.sock = ws_connect(ws_url)
        self.mid = 1
        self.events = []
        self.console_errors = []
        self.network_failures = []
        self.allow_409 = False

    def _record_event(self, msg):
        self.events.append(msg)
        m = msg.get("method", "")
        p = msg.get("params", {})
        if m == "Runtime.exceptionThrown":
            self.console_errors.append(f"JS exception: {json.dumps(p.get('exceptionDetails', {}))}")
        elif m == "Runtime.consoleAPICalled" and p.get("type") == "error":
            args_txt = " ".join(str(a.get("value", a.get("description", ""))) for a in p.get("args", []))
            if not (self.allow_409 and "409" in args_txt):
                self.console_errors.append(f"console.error: {args_txt}")
        elif m == "Network.responseReceived":
            resp = p.get("response", {})
            status = int(resp.get("status", 0))
            url = str(resp.get("url", ""))
            if status >= 400:
                if self.allow_409 and status == 409 and "/api/catalog/tags" in url:
                    return
                self.network_failures.append(f"HTTP {status} {url}")
        elif m == "Network.loadingFailed":
            err_txt = str(p.get("errorText", "failed"))
            if not p.get("canceled"):
                self.network_failures.append(f"Network.loadingFailed: {err_txt}")

    def call(self, method: str, params=None):
        mid = self.mid
        self.mid += 1
        ws_send(self.sock, json.dumps({"id": mid, "method": method, "params": params or {}}))
        while True:
            msg = json.loads(ws_recv(self.sock))
            if msg.get("id") == mid:
                if "error" in msg:
                    raise RuntimeError(f"CDP {method} error: {msg['error']}")
                return msg.get("result", {})
            self._record_event(msg)

    def drain(self):
        self.sock.settimeout(0.05)
        try:
            while True:
                msg = json.loads(ws_recv(self.sock))
                self._record_event(msg)
        except (TimeoutError, socket.timeout, EOFError):
            pass
        finally:
            self.sock.settimeout(15)

    def eval_js(self, expr: str):
        res = self.call(
            "Runtime.evaluate",
            {"expression": expr, "awaitPromise": True, "returnByValue": True},
        )
        if "exceptionDetails" in res:
            raise RuntimeError(f"JS exception: {json.dumps(res['exceptionDetails'])}")
        return res.get("result", {}).get("value")

    def wait_for(self, selector: str, timeout: float = 8.0):
        deadline = time.time() + timeout
        while time.time() < deadline:
            found = self.eval_js(f"Boolean(document.querySelector({json.dumps(selector)}))")
            if found:
                return
            time.sleep(0.1)
        toasts = self.eval_js("Array.from(document.querySelectorAll('.toast')).map(e => e.textContent)")
        raise RuntimeError(f"Timed out waiting for selector: {selector} (toasts={toasts!r}, net={self.network_failures!r}, err={self.console_errors!r})")

    def click(self, selector: str):
        self.wait_for(selector)
        ok = self.eval_js(
            f"""(() => {{
                const el = document.querySelector({json.dumps(selector)});
                if (!el) return false;
                el.click();
                return true;
            }})()"""
        )
        if not ok:
            raise RuntimeError(f"Failed to click {selector}")

    def fill(self, selector: str, value: str):
        self.wait_for(selector)
        self.eval_js(
            f"""(() => {{
                const el = document.querySelector({json.dumps(selector)});
                el.focus();
                el.value = {json.dumps(value)};
                el.dispatchEvent(new Event('input', {{ bubbles: true }}));
                el.dispatchEvent(new Event('change', {{ bubbles: true }}));
            }})()"""
        )

    def snap(self, name: str):
        if not SCREENSHOT_DIR:
            return
        res = self.call("Page.captureScreenshot", {"format": "png"})
        data = res.get("data")
        if data:
            (SCREENSHOT_DIR / f"{name}.png").write_bytes(base64.b64decode(data))


def compute_v8_coverage(js_scripts: dict[str, int], js_cov: list[dict], css_sheets: dict[str, int], css_cov: list[dict]):
    # Chrome DevTools innermost-range-wins algorithm across all snapshots:
    # For each byte offset 0..max_end, track whether any snapshot executed it.
    js_exec_by_file: dict[str, bytearray] = {}
    for entry in js_cov:
        url = entry.get("url", "")
        if "/src/" not in url:
            continue
        rel = url.split("://", 1)[-1].split("/", 1)[-1]
        disk_path = WEB_DIR / rel
        max_end = max(js_scripts.get(url, 0), disk_path.stat().st_size if disk_path.is_file() else 0)
        for fn in entry.get("functions", []):
            for r in fn.get("ranges", []):
                max_end = max(max_end, r.get("endOffset", 0))
        if max_end <= 0:
            continue
        # Per-snapshot innermost range wins: sort outermost -> innermost
        snap_state = bytearray(max_end)
        flat_ranges = []
        for fn in entry.get("functions", []):
            for r in fn.get("ranges", []):
                s = max(0, r.get("startOffset", 0))
                e = min(max_end, r.get("endOffset", 0))
                if e > s:
                    flat_ranges.append((e - s, s, e, 1 if r.get("count", 0) > 0 else 0))
        flat_ranges.sort(key=lambda t: -t[0])
        for _, s, e, val in flat_ranges:
            snap_state[s:e] = bytes([val]) * (e - s)

        acc = js_exec_by_file.get(rel)
        if acc is None:
            js_exec_by_file[rel] = snap_state
        else:
            if len(acc) < max_end:
                acc.extend(b"\x00" * (max_end - len(acc)))
            for i in range(max_end):
                if snap_state[i]:
                    acc[i] = 1

    js_files = {}
    for rel, acc in sorted(js_exec_by_file.items()):
        total = len(acc)
        covered = sum(acc)
        js_files[rel] = {
            "total_bytes": total,
            "covered_bytes": covered,
            "pct": round(100.0 * covered / total, 2) if total else 0.0,
        }

    css_total = 0
    css_used = 0
    css_seen = {}
    for u in css_cov:
        sid = u.get("styleSheetId", "")
        if u.get("used"):
            s, e = u.get("startOffset", 0), u.get("endOffset", 0)
            css_seen.setdefault(sid, []).append((s, e))
    for sid, total in css_sheets.items():
        if total <= 0:
            continue
        css_total += total
        ivs = sorted(css_seen.get(sid, []))
        merged = []
        for s, e in ivs:
            if not merged or s > merged[-1][1]:
                merged.append([s, e])
            else:
                merged[-1][1] = max(merged[-1][1], e)
        css_used += min(total, sum(e - s for s, e in merged))

    total_js_bytes = sum(v["total_bytes"] for v in js_files.values())
    covered_js_bytes = sum(v["covered_bytes"] for v in js_files.values())
    return {
        "js": {
            "files": js_files,
            "total_bytes": total_js_bytes,
            "covered_bytes": covered_js_bytes,
            "pct": round(100.0 * covered_js_bytes / total_js_bytes, 2) if total_js_bytes else 0.0,
        },
        "css": {
            "total_bytes": css_total,
            "covered_bytes": css_used,
            "pct": round(100.0 * css_used / css_total, 2) if css_total else 0.0,
        },
    }


def main():
    tmp_root = pathlib.Path(tempfile.mkdtemp(prefix="mudroom_ui_e2e_"))
    server_proc = None
    chrome_proc = None
    try:
        home_dir = tmp_root / "home"
        cfg_dir = home_dir / ".config"
        data_dir = home_dir / ".local" / "share"
        cache_dir = home_dir / ".cache"
        for d in (home_dir, cfg_dir, data_dir, cache_dir):
            d.mkdir(parents=True, exist_ok=True)

        env = os.environ.copy()
        env["HOME"] = str(home_dir)
        env["XDG_CONFIG_HOME"] = str(cfg_dir)
        env["XDG_DATA_HOME"] = str(data_dir)
        env["XDG_CACHE_HOME"] = str(cache_dir)
        env["MUDROOM_DISABLE_KEYCHAIN"] = "1"
        for k in (
            "IMP_CONFIG_PATH",
            "IMP_SECRET_BACKEND",
            "GEMINI_API_KEY",
            "GOOGLE_API_KEY",
            "XAI_API_KEY",
            "OPENAI_API_KEY",
            "MUDROOM_VLM_ENDPOINT",
            "MUDROOM_VLM_API_KEY",
            "MUDROOM_VLM_DIALECT",
            "MUDROOM_VLM_MODEL",
            "DBUS_SESSION_BUS_ADDRESS",
        ):
            env.pop(k, None)

        card_src = tmp_root / "card_src"
        import_src = tmp_root / "import_src"
        archive_dst = tmp_root / "archive_dst"
        publish_dst = tmp_root / "publish_dst"
        for d in (card_src, import_src, archive_dst, publish_dst):
            d.mkdir(parents=True, exist_ok=True)

        (card_src / "IMG_001.png").write_bytes(make_scenic_png(240, 160, "sunset"))
        (card_src / "IMG_002.png").write_bytes(make_scenic_png(240, 160, "portrait"))
        (import_src / "IMG_003.png").write_bytes(make_scenic_png(240, 160, "forest"))
        (import_src / "IMG_004.png").write_bytes(make_scenic_png(240, 160, "sunset"))
        (import_src / "IMG_005.png").write_bytes(make_scenic_png(240, 160, "portrait"))
        for idx, (fname, rating, tag) in enumerate([
            ("IMG_003", 3, "Nature|Forest"),
            ("IMG_004", 4, "Place|Japan|Tokyo"),
            ("IMG_005", 5, "People|Studio"),
        ]):
            (import_src / f"{fname}.xmp").write_text(
                '<?xpacket begin="" id="W5M0MpCehiHzreSzNTczkc9d"?>\n'
                '<x:xmpmeta xmlns:x="adobe:ns:meta/">\n'
                ' <rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#">\n'
                f'  <rdf:Description rdf:about="" xmlns:xmp="http://ns.adobe.com/xap/1.0/" xmlns:dc="http://purl.org/dc/elements/1.1/" xmp:Rating="{rating}">\n'
                f'   <dc:subject><rdf:Bag><rdf:li>{tag}</rdf:li></rdf:Bag></dc:subject>\n'
                '  </rdf:Description>\n'
                ' </rdf:RDF>\n'
                '</x:xmpmeta>\n'
                '<?xpacket end="w"?>\n',
                encoding="utf-8",
            )

        # Boot test-only `ui_e2e_harness --port 0`
        server_proc = subprocess.Popen(
            [HARNESS_BIN, "--bind", "127.0.0.1", "--port", "0", "--web-dir", str(WEB_DIR), "--no-config"],
            cwd=str(tmp_root),
            env=env,
            stdout=subprocess.PIPE,
            stderr=subprocess.STDOUT,
            text=True,
        )

        base_url = None
        deadline = time.time() + 15.0
        server_logs = []
        while time.time() < deadline:
            line = server_proc.stdout.readline()
            if not line:
                if server_proc.poll() is not None:
                    raise RuntimeError(f"ui_e2e_harness exited early ({server_proc.returncode}): {''.join(server_logs)}")
                time.sleep(0.05)
                continue
            server_logs.append(line)
            m = re.search(r"http://127\.0\.0\.1:\d+/?", line)
            if m:
                base_url = m.group(0).rstrip("/")
                break
        if not base_url:
            raise RuntimeError(f"Timed out waiting for ui_e2e_harness URL. Logs:\n{''.join(server_logs)}")
        print(f"  ✓ ui_e2e_harness listening at {base_url}")

        # Launch headless Chrome
        chrome_profile = tmp_root / "chrome_profile"
        chrome_profile.mkdir(parents=True, exist_ok=True)
        chrome_proc = subprocess.Popen(
            [
                CHROME_BIN,
                "--headless=new",
                "--no-sandbox",
                "--disable-gpu",
                "--disable-dev-shm-usage",
                f"--user-data-dir={chrome_profile}",
                "--remote-debugging-port=0",
                "about:blank",
            ],
            stdout=subprocess.DEVNULL,
            stderr=subprocess.PIPE,
            text=True,
        )

        devtools_port = None
        deadline = time.time() + 15.0
        port_file = chrome_profile / "DevToolsActivePort"
        while time.time() < deadline:
            if port_file.is_file():
                lines = port_file.read_text(encoding="utf-8").strip().splitlines()
                if lines and lines[0].isdigit():
                    devtools_port = int(lines[0])
                    break
            time.sleep(0.1)
        if not devtools_port:
            raise RuntimeError("Timed out waiting for Chrome DevToolsActivePort")

        pages = json.loads(urllib.request.urlopen(f"http://127.0.0.1:{devtools_port}/json/list", timeout=5).read())
        ws_url = pages[0]["webSocketDebuggerUrl"]
        cdp = CdpClient(ws_url)
        for mname in ("Page.enable", "Runtime.enable", "Network.enable", "DOM.enable", "CSS.enable", "Profiler.enable"):
            cdp.call(mname)

        cdp.call("Profiler.startPreciseCoverage", {"callCount": True, "detailed": True})
        cdp.call("CSS.startRuleUsageTracking")
        cdp.call(
            "Emulation.setDeviceMetricsOverride",
            {"width": 1440, "height": 900, "deviceScaleFactor": 1, "mobile": False},
        )

        cdp.call("Page.navigate", {"url": f"{base_url}/"})
        cdp.wait_for("#app-main", timeout=10.0)
        time.sleep(1.5)

        # Generate a genuine JPEG fixture via Chrome's canvas encoder alongside the PNGs + XMPs.
        jpg_b64 = cdp.eval_js("""(() => {
            const c = document.createElement('canvas');
            c.width = 240; c.height = 160;
            const x = c.getContext('2d');
            const g = x.createLinearGradient(0, 0, 240, 160);
            g.addColorStop(0, '#e07a5f');
            g.addColorStop(0.5, '#81b29a');
            g.addColorStop(1, '#3d405b');
            x.fillStyle = g;
            x.fillRect(0, 0, 240, 160);
            return c.toDataURL('image/jpeg', 0.92).split(',')[1];
        })()""")
        jpg_bytes = base64.b64decode(jpg_b64)
        (import_src / "IMG_006.jpg").write_bytes(jpg_bytes)

        def make_rgb8_tiff(width: int, height: int) -> bytes:
            raw_px = bytearray()
            for y in range(height):
                for x in range(width):
                    raw_px.extend(((x * 9 + y * 5) % 240, (x * 4 + y * 11) % 240, 120))
            ifd_offset = 8
            n_entries = 9
            bps_offset = ifd_offset + 2 + n_entries * 12 + 4
            pixel_offset = bps_offset + 6
            entries = [
                (256, 4, 1, width),
                (257, 4, 1, height),
                (258, 3, 3, bps_offset),
                (259, 3, 1, 1),
                (262, 3, 1, 2),
                (273, 4, 1, pixel_offset),
                (277, 3, 1, 3),
                (278, 4, 1, height),
                (279, 4, 1, len(raw_px)),
            ]
            buf = bytearray(struct.pack("<2sHI", b"II", 42, ifd_offset))
            buf.extend(struct.pack("<H", n_entries))
            for tag, typ, cnt, val in entries:
                buf.extend(struct.pack("<HHII", tag, typ, cnt, val))
            buf.extend(struct.pack("<I", 0))
            buf.extend(struct.pack("<HHH", 8, 8, 8))
            buf.extend(raw_px)
            return bytes(buf)

        # Build realistic Lightroom .lrcat + Smart Previews.lrdata + Previews.lrdata fixture
        lr_dir = tmp_root / "lr_fixture"
        lr_shoot = lr_dir / "Shoot"
        lr_sp = lr_dir / "Studio Smart Previews.lrdata"
        lr_std = lr_dir / "Studio Previews.lrdata"
        for d in (lr_shoot, lr_sp / "A", lr_std / "B"):
            d.mkdir(parents=True, exist_ok=True)
        lr_jpg_b64 = cdp.eval_js("""(() => {
            const c = document.createElement('canvas');
            c.width = 240; c.height = 160;
            const x = c.getContext('2d');
            const g = x.createLinearGradient(0, 160, 240, 0);
            g.addColorStop(0, '#264653');
            g.addColorStop(0.5, '#2a9d8f');
            g.addColorStop(1, '#e9c46a');
            x.fillStyle = g;
            x.fillRect(0, 0, 240, 160);
            return c.toDataURL('image/jpeg', 0.92).split(',')[1];
        })()""")
        lr_jpg_bytes = base64.b64decode(lr_jpg_b64)
        (lr_shoot / "LR_001.jpg").write_bytes(lr_jpg_bytes)
        (lr_sp / "A" / "file-off-2.dng").write_bytes(make_rgb8_tiff(32, 24))
        (lr_std / "B" / "img-off-2-deadbeef01234567.lrprev").write_bytes(b"AgHg\x00\x01\x00\x00" + jpg_bytes)
        with sqlite3.connect(lr_sp / "root-pixels.db") as sp_conn:
            sp_conn.executescript(
                "CREATE TABLE RootPixels (uuid TEXT, digest TEXT);\n"
                "INSERT INTO RootPixels VALUES ('file-off-2', '1234');\n"
            )
        with sqlite3.connect(lr_std / "previews.db") as std_conn:
            std_conn.executescript(
                "CREATE TABLE ImageCacheEntry (imageId INTEGER, uuid TEXT, digest TEXT);\n"
                "INSERT INTO ImageCacheEntry VALUES (102, 'img-off-2', 'deadbeef01234567');\n"
            )
        lrcat_path = lr_dir / "Studio.lrcat"
        with sqlite3.connect(lrcat_path) as lr_conn:
            lr_conn.executescript(
                """
                CREATE TABLE AgLibraryRootFolder (id_local INTEGER PRIMARY KEY, absolutePath TEXT, relativePathFromCatalog TEXT, name TEXT);
                CREATE TABLE AgLibraryFolder (id_local INTEGER PRIMARY KEY, rootFolder INTEGER, pathFromRoot TEXT);
                CREATE TABLE AgLibraryFile (id_local INTEGER PRIMARY KEY, folder INTEGER, baseName TEXT, extension TEXT, idx_filename TEXT, lc_idx_filename TEXT, id_global TEXT);
                CREATE TABLE Adobe_images (id_local INTEGER PRIMARY KEY, rootFile INTEGER, id_global TEXT, masterImage INTEGER, copyName TEXT, captureTime TEXT, rating REAL, pick REAL, colorLabels TEXT, orientation TEXT);
                CREATE TABLE AgLibraryCollection (id_local INTEGER PRIMARY KEY, name TEXT, parent INTEGER, creationId TEXT);
                CREATE TABLE AgLibraryCollectionImage (id_local INTEGER PRIMARY KEY, collection INTEGER, image INTEGER, positionInCollection REAL);
                INSERT INTO AgLibraryRootFolder VALUES (1, '', 'Shoot/', 'Shoot');
                INSERT INTO AgLibraryRootFolder VALUES (2, '/offline/LrDrive', NULL, 'LrDrive');
                INSERT INTO AgLibraryFolder VALUES (10, 1, '');
                INSERT INTO AgLibraryFolder VALUES (20, 2, '2026/');
                INSERT INTO AgLibraryFile VALUES (1, 10, 'LR_001', 'JPG', 'LR_001.jpg', 'lr_001.jpg', 'file-lr-1');
                INSERT INTO AgLibraryFile VALUES (2, 20, 'OFF_002', 'ARW', 'OFF_002.ARW', 'off_002.arw', 'file-off-2');
                INSERT INTO Adobe_images VALUES (101, 1, 'img-lr-1', NULL, NULL, '2026-07-04T09:15:00Z', 5, 1, 'Red', 'AB');
                INSERT INTO Adobe_images VALUES (102, 2, 'img-off-2', NULL, NULL, '2026-07-05T10:00:00Z', 4, 0, 'Blue', 'AB');
                INSERT INTO AgLibraryCollection VALUES (300, 'LrSelects', NULL, 'com.adobe.ag.library.collection');
                INSERT INTO AgLibraryCollectionImage VALUES (1, 300, 101, 1.0);
                """
            )
            lr_conn.execute("UPDATE AgLibraryRootFolder SET absolutePath = ? WHERE id_local = 1", (str(lr_shoot),))
        offline_dst = tmp_root / "offline_dst"

        # 1. Verify Tauri-only web shell (zero SW/auth/PWA dead code) and initial transfer payload < 90 KB
        sw_and_perf = cdp.eval_js(
            """(async () => {
                const regs = await navigator.serviceWorker?.getRegistrations?.() || [];
                const nav = performance.getEntriesByType('navigation')[0];
                const res = performance.getEntriesByType('resource')
                  .filter((r) => /\\.(css|js|html)(\\?|$)/.test(r.name));
                const breakdown = res.map((r) => ({ name: r.name.split('/').slice(-2).join('/'), bytes: r.encodedBodySize || r.transferSize || 0 }));
                const appBytes = (nav?.encodedBodySize || nav?.transferSize || 0) +
                  breakdown.reduce((acc, r) => acc + r.bytes, 0);
                return {
                    isSecureContext: window.isSecureContext,
                    swCount: regs.length,
                    hasAuthOverlay: Boolean(document.getElementById('auth-overlay')),
                    hasManifestLink: Boolean(document.querySelector('link[rel="manifest"]')),
                    appBytes,
                    breakdown,
                };
            })()"""
        )
        if not sw_and_perf.get("isSecureContext"):
            raise RuntimeError("window.isSecureContext is false")
        if sw_and_perf.get("swCount", 0) != 0:
            raise RuntimeError(f"Unexpected Service Worker registrations in Tauri-only web shell: {sw_and_perf.get('swCount')}")
        if sw_and_perf.get("hasAuthOverlay") or sw_and_perf.get("hasManifestLink"):
            raise RuntimeError(f"Legacy PWA/auth elements present in web/index.html: {sw_and_perf}")
        init_kb = sw_and_perf.get("appBytes", 0) / 1024.0
        if init_kb > 90.0:
            raise RuntimeError(f"Initial app bundle payload {init_kb:.2f} KB exceeds 90.0 KB budget: {sw_and_perf.get('breakdown')}")
        boot_names = [b["name"] for b in sw_and_perf.get("breakdown", [])]
        if any("photo.css" in n or "edit.css" in n or "catalog.js" in n or "proposals.js" in n or "views/ai.js" in n for n in boot_names):
            raise RuntimeError(f"Lazy photo/edit/proposals/ai assets leaked onto cold Setup boot: {boot_names}")
        print(f"  ✓ Tauri-only web shell clean (0 SW/PWA/auth), initial app payload={init_kb:.2f} KB (<= 90.0 KB)")

        # Verify cold narrow/mobile Setup boot does NOT prematurely load catalog.js / photo.css via updateBreakpoint()
        cdp.call("Emulation.setDeviceMetricsOverride", {"width": 390, "height": 844, "deviceScaleFactor": 2, "mobile": True})
        cdp.call("Page.reload", {"ignoreCache": True})
        cdp.wait_for("#app-main", timeout=10.0)
        time.sleep(0.5)
        mobile_cold = cdp.eval_js("""(() => {
            const nav = performance.getEntriesByType('navigation')[0];
            const res = performance.getEntriesByType('resource').filter((r) => /\\.(css|js|html)(\\?|$)/.test(r.name));
            const breakdown = res.map((r) => ({ name: r.name.split('/').slice(-2).join('/'), bytes: r.encodedBodySize || r.transferSize || 0 }));
            const appBytes = (nav?.encodedBodySize || nav?.transferSize || 0) + breakdown.reduce((acc, r) => acc + r.bytes, 0);
            return { appBytes, breakdown, view: document.getElementById('app-main')?.dataset?.view || '' };
        })()""")
        mobile_cold_kb = mobile_cold.get("appBytes", 0) / 1024.0
        mobile_names = [b["name"] for b in mobile_cold.get("breakdown", [])]
        if mobile_cold.get("view") != "onboarding" or any("photo.css" in n or "catalog.js" in n for n in mobile_names) or mobile_cold_kb > 90.0:
            raise RuntimeError(f"Cold mobile Setup boot failed lazy gate ({mobile_cold_kb:.2f} KB, view={mobile_cold.get('view')}): {mobile_names}")
        print(f"  ✓ Cold mobile 390x844 Setup payload={mobile_cold_kb:.2f} KB (<= 90.0 KB, no premature catalog/photo.css)")
        cdp.call("Emulation.setDeviceMetricsOverride", {"width": 1440, "height": 900, "deviceScaleFactor": 1, "mobile": False})
        time.sleep(0.2)

        def close_backoffice():
            if cdp.eval_js("Boolean(document.querySelector('[data-testid=\"backoffice-close-btn\"]'))"):
                cdp.click('[data-testid="backoffice-close-btn"]')
                time.sleep(0.15)

        TAB_TO_SECTION = {
            "bo-tab-setup": "setup",
            "io-subtab-locations": "locations",
            "io-subtab-watchers": "watchers",
            "io-subtab-ingest": "ingest",
            "io-subtab-repos": "repos",
            "bo-tab-settings": "appearance",
            "bo-tab-keyboard": "keyboard",
            "bo-tab-advanced": "advanced",
        }

        def open_backoffice_tab(tab_testid: str, is_mobile: bool = False):
            sec = TAB_TO_SECTION.get(tab_testid, tab_testid)
            if not cdp.eval_js("Boolean(document.querySelector('[data-testid=\"backoffice-sheet\"]'))"):
                cdp.click('[data-testid="nav-settings"]')
                cdp.wait_for('[data-testid="backoffice-sheet"]')
                collapsed_chk = cdp.eval_js(
                    "Array.from(document.querySelectorAll('.settings-section')).every(d => !d.open)"
                )
                if not collapsed_chk:
                    raise RuntimeError("Settings sections were not collapsed by default on open")
            if cdp.eval_js("Boolean(document.querySelector('[data-testid=\"settings-search-input\"]')?.value)"):
                cdp.fill('[data-testid="settings-search-input"]', "")
                time.sleep(0.1)
            cdp.wait_for(f'[data-testid="settings-summary-{sec}"]')
            is_open = cdp.eval_js(f"Boolean(document.querySelector('.settings-section[data-section-id=\"{sec}\"]')?.open)")
            if not is_open:
                cdp.click(f'[data-testid="settings-summary-{sec}"]')
                time.sleep(0.2)

        def open_view(view_id: str, is_mobile: bool = False):
            if view_id == "catalog":
                close_backoffice()
                if cdp.eval_js("Boolean(document.querySelector('[data-testid=\"detail-back-btn\"]'))"):
                    cdp.click('[data-testid="detail-back-btn"]')
                    cdp.wait_for('[data-testid="view-catalog"]')
                if cdp.eval_js("Boolean(document.querySelector('[data-testid=\"view-people\"]'))"):
                    if cdp.eval_js("Boolean(document.querySelector('button[title=\"Back to contact sheet (G)\"]'))"):
                        cdp.click('button[title="Back to contact sheet (G)"]')
                    elif not is_mobile:
                        cdp.click('[data-testid="catalog-all-photos-btn"]')
                    time.sleep(0.2)
                elif cdp.eval_js("Boolean(document.querySelector('[data-testid=\"catalog-grid-tab-btn\"]:not(.is-active)'))"):
                    cdp.click('[data-testid="catalog-grid-tab-btn"]')
                    time.sleep(0.15)
            elif view_id == "edit":
                open_view("catalog", is_mobile=is_mobile)
                if is_mobile:
                    cdp.wait_for('[data-testid="catalog-contact-grid"] .tile')
                    cdp.click('[data-testid="catalog-contact-grid"] .tile')
                else:
                    if not cdp.eval_js("Boolean(document.querySelector('[data-testid=\"catalog-inspector\"]'))"):
                        cdp.click('[data-testid="catalog-inspector-toggle"]')
                        cdp.wait_for('[data-testid="catalog-inspector"]')
                    cdp.click('[data-testid="inspector-open-edit-btn"]')
                cdp.wait_for('[data-testid="view-edit"]')
            elif view_id == "people":
                open_view("catalog", is_mobile=is_mobile)
                if is_mobile:
                    cdp.click('[data-testid="catalog-filters-btn"]')
                    cdp.wait_for('[data-testid="people-manage-btn"]')
                cdp.click('[data-testid="people-manage-btn"]')
                cdp.wait_for('[data-testid="view-people"]')
            elif view_id == "onboarding":
                open_backoffice_tab("bo-tab-setup", is_mobile=is_mobile)
            elif view_id == "io":
                open_backoffice_tab("io-subtab-locations", is_mobile=is_mobile)
            elif view_id == "settings":
                open_backoffice_tab("bo-tab-settings", is_mobile=is_mobile)

        nav_labels = cdp.eval_js("""(() => ({
            hasPrimaryNav: Boolean(document.getElementById('primary-nav')),
            hasMobileNav: Boolean(document.getElementById('mobile-nav')),
            hasLegacyCatalog: Boolean(document.querySelector('[data-testid="nav-catalog"]')),
            hasLegacyEdit: Boolean(document.querySelector('[data-testid="nav-edit"]')),
            hasLegacyPeople: Boolean(document.querySelector('[data-testid="nav-people"]')),
            hasGear: Boolean(document.querySelector('[data-testid="nav-settings"]')),
            hasLegacyIo: Boolean(document.querySelector('[data-testid="nav-io"]')),
            hasLegacySetup: Boolean(document.querySelector('[data-testid="nav-onboarding"]')),
        }))()""")
        if (
            nav_labels.get("hasPrimaryNav")
            or nav_labels.get("hasMobileNav")
            or nav_labels.get("hasLegacyCatalog")
            or nav_labels.get("hasLegacyEdit")
            or nav_labels.get("hasLegacyPeople")
            or not nav_labels.get("hasGear")
            or nav_labels.get("hasLegacyIo")
            or nav_labels.get("hasLegacySetup")
        ):
            raise RuntimeError(f"Zero-tab top-bar check failed: {nav_labels}")

        # 2. Onboarding: validate empty path inline error, then import fixture folder directly (auto-init + format='folder')
        lib_path = str(tmp_root / ".mudroom" / "library.sqlite")
        cdp.wait_for('[data-testid="library-status-card"]')
        if cdp.eval_js("Boolean(document.querySelector('[data-testid=\"onboard-library-path\"]'))"):
            cdp.fill('[data-testid="onboard-library-path"]', lib_path)
        if cdp.eval_js("Boolean(document.querySelector('[data-testid=\"onboard-import-path\"]'))"):
            # Verify empty source path surfaces an actionable inline error without HTTP errors
            cdp.fill('[data-testid="onboard-import-path"]', "")
            cdp.click('[data-testid="onboard-import-btn"]')
            deadline_err = time.time() + 4.0
            err_txt = ""
            while time.time() < deadline_err:
                err_txt = cdp.eval_js("document.querySelector('[data-testid=\"onboard-import-result\"]')?.innerText || ''") or ""
                if err_txt.startswith("Error:"):
                    break
                time.sleep(0.08)
            if not err_txt.startswith("Error:"):
                raise RuntimeError(f"Empty source path did not show inline error: {err_txt!r}")

            # Select explicit Folder Scan ('folder') on fresh/uninitialized library
            cdp.eval_js("""(() => {
                const s = document.querySelector('[data-testid="onboard-import-format"]');
                if (s) { s.value = 'folder'; s.dispatchEvent(new Event('change', { bubbles: true })); }
            })()""")
            cdp.fill('[data-testid="onboard-import-path"]', str(import_src))
            cdp.click('[data-testid="onboard-import-btn"]')
            deadline_imp = time.time() + 6.0
            import_txt = ""
            while time.time() < deadline_imp:
                import_txt = cdp.eval_js("document.querySelector('[data-testid=\"onboard-import-result\"]')?.innerText || ''") or ""
                if import_txt != err_txt and ("Imported" in import_txt or "Error" in import_txt):
                    break
                time.sleep(0.1)
            if "Imported" not in import_txt:
                raise RuntimeError(f"onboard-import-btn failed: {import_txt!r}")
            deadline_pill = time.time() + 6.0
            count1 = 0
            while time.time() < deadline_pill:
                status_txt = cdp.eval_js("document.querySelector('[data-testid=\"library-status-card\"]')?.innerText || ''") or ""
                btn_idle = cdp.eval_js("Boolean(document.querySelector('[data-testid=\"onboard-import-btn\"]:not(:disabled)'))")
                m_cnt = re.search(r"(\d+)\s+photos?", status_txt)
                if m_cnt and int(m_cnt.group(1)) >= 4 and btn_idle:
                    count1 = int(m_cnt.group(1))
                    break
                time.sleep(0.1)
            if count1 < 4:
                raise RuntimeError(f"Setup status card did not reflect folder import: {status_txt!r}")
            time.sleep(0.15)
            print(f"  ✓ Onboarding folder import: {import_txt}")

            # Import .lrcat + Smart Previews.lrdata + Previews.lrdata via UI Library
            cdp.fill('[data-testid="onboard-import-path"]', str(lrcat_path))
            cdp.eval_js("""(() => {
                const s = document.querySelector('[data-testid="onboard-import-format"]');
                if (s) { s.value = 'lightroom'; s.dispatchEvent(new Event('change', { bubbles: true })); }
            })()""")
            cdp.click('[data-testid="onboard-import-btn"]')
            deadline_lr = time.time() + 8.0
            lr_txt = ""
            while time.time() < deadline_lr:
                lr_txt = cdp.eval_js("document.querySelector('[data-testid=\"onboard-import-result\"]')?.innerText || ''")
                if ("lightroom" in lr_txt and "Imported" in lr_txt) or lr_txt.startswith("Error"):
                    break
                time.sleep(0.1)
            if "Imported" not in lr_txt or "lightroom" not in lr_txt:
                raise RuntimeError(f"Lightroom .lrcat UI import failed: {lr_txt!r}")
            deadline_pill2 = time.time() + 8.0
            status_txt2 = ""
            count2 = 0
            while time.time() < deadline_pill2:
                status_txt2 = cdp.eval_js("document.querySelector('[data-testid=\"library-status-card\"]')?.innerText || ''") or ""
                btn_idle2 = cdp.eval_js("Boolean(document.querySelector('[data-testid=\"onboard-import-btn\"]:not(:disabled)'))")
                m_cnt2 = re.search(r"(\d+)\s+photos?", status_txt2)
                if m_cnt2 and int(m_cnt2.group(1)) > count1 and btn_idle2:
                    count2 = int(m_cnt2.group(1))
                    break
                time.sleep(0.1)
            if count2 <= count1:
                raise RuntimeError(f"Setup status card did not reflect imported .lrcat assets (before={count1}): {status_txt2!r}")
            print(f"  ✓ Onboarding Lightroom (.lrcat + .lrdata) import: {lr_txt}")
        conflict_hub = tmp_root / "conflict_hub"
        conflict_hub.mkdir(parents=True, exist_ok=True)
        cdp.eval_js("(() => { const d = document.querySelector('[data-testid=\"onboard-mirror-details\"]'); if (d) d.open = true; })()")
        cdp.fill('[data-testid="onboard-mirror-name"]', "origin")
        cdp.fill('[data-testid="onboard-mirror-uri"]', f"file://{conflict_hub}")
        cdp.eval_js("""(() => {
            const k = document.querySelector('[data-testid="onboard-mirror-kind"]');
            if (k) { k.value = 'transport_bundle'; k.dispatchEvent(new Event('change', { bubbles: true })); }
        })()""")
        cdp.click('[data-testid="onboard-connect-mirror-btn"]')
        deadline_mir = time.time() + 6.0
        while time.time() < deadline_mir:
            if cdp.eval_js("Boolean(document.querySelector('[data-testid=\"onboard-mirror-result\"]'))"):
                break
            time.sleep(0.1)
        if not cdp.eval_js("Boolean(document.querySelector('[data-testid=\"onboard-mirror-result\"]'))"):
            toasts = cdp.eval_js("Array.from(document.querySelectorAll('.toast')).map(e => e.textContent)")
            raise RuntimeError(f"onboard-connect-mirror-btn did not succeed (toasts={toasts!r})")
        cdp.snap("01_onboarding_desktop")
        open_backoffice_tab("io-subtab-repos")
        cdp.wait_for('[data-testid="repos-sync-all-btn"]')
        cdp.click('[data-testid="repos-sync-all-btn"]')
        deadline_push = time.time() + 10.0
        while time.time() < deadline_push:
            if (conflict_hub / "ckpt").exists() or (conflict_hub / "ops").exists():
                break
            time.sleep(0.1)
        if not ((conflict_hub / "ckpt").exists() or (conflict_hub / "ops").exists()):
            toasts = cdp.eval_js("Array.from(document.querySelectorAll('.toast')).map(e => e.textContent)")
            repo_txt = cdp.eval_js("document.querySelector('[data-testid=\"backoffice-sheet\"]')?.innerText || ''")
            raise RuntimeError(f"Initial mirror push to {conflict_hub} failed (toasts={toasts!r}, hub={list(conflict_hub.iterdir())!r}, sheet={repo_txt[:300]!r})")

        # 3. Back Office I/O + Library Cull
        open_backoffice_tab("io-subtab-locations")
        cdp.wait_for('[data-testid="loc-open-add-btn"]')
        for loc_name_val, loc_uri_val, min_rows in (
            ("TestCard", f"file://{card_src}", 1),
            ("TestArchive", f"file://{archive_dst}", 2),
            ("TestOfflineDest", f"file://{offline_dst}", 3),
        ):
            cdp.click('[data-testid="loc-open-add-btn"]')
            cdp.wait_for('[data-testid="loc-name-input"]')
            cdp.fill('[data-testid="loc-name-input"]', loc_name_val)
            cdp.fill('[data-testid="loc-uri-input"]', loc_uri_val)
            cdp.click('[data-testid="loc-add-btn"]')
            deadline_loc = time.time() + 8.0
            while time.time() < deadline_loc:
                if cdp.eval_js(f"document.body.innerText.includes({json.dumps(loc_name_val)}) && document.querySelectorAll('[data-testid^=\"location-row-\"]').length >= {min_rows}"):
                    break
                time.sleep(0.08)
        cdp.click('[data-testid="loc-probe-all-btn"]')
        time.sleep(0.3)

        # Scan TestCard if scan button is rendered
        cdp.wait_for('[data-testid^="scan-loc-"]', timeout=8.0)
        cdp.eval_js("document.querySelector('[data-testid^=\"scan-loc-\"]').click()")
        time.sleep(0.5)
        # Exercise LocationDef policy + local mount alias modal
        cdp.wait_for('[data-testid^="policy-loc-"]', timeout=6.0)
        cdp.eval_js("document.querySelector('[data-testid^=\"policy-loc-\"]').click()")
        cdp.wait_for('[data-testid="loc-policy-modal"]', timeout=6.0)
        cdp.eval_js("""(() => {
            const t = document.querySelector('[data-testid="loc-def-trust-select"]');
            const w = document.querySelector('[data-testid="loc-def-wanted-select"]');
            if (t) { t.value = 'semi_trusted'; t.dispatchEvent(new Event('change', { bubbles: true })); }
            if (w) { w.value = 'partial'; w.dispatchEvent(new Event('change', { bubbles: true })); }
        })()""")
        cdp.click('[data-testid="loc-def-save-btn"]')
        deadline_pol = time.time() + 6.0
        while time.time() < deadline_pol:
            if cdp.eval_js("!document.querySelector('[data-testid=\"loc-policy-modal\"]') && document.body.innerText.includes('Semi-trusted')"):
                break
            time.sleep(0.08)
        if cdp.eval_js("Boolean(document.querySelector('[data-testid=\"loc-policy-modal\"]'))"):
            raise RuntimeError("loc-policy-modal stayed open after clicking Save Synced Policy")
        if not cdp.eval_js("document.body.innerText.includes('Semi-trusted')"):
            raise RuntimeError("LocationDef semi_trusted policy did not persist to Back Office Locations table")
        cdp.eval_js("document.querySelector('[data-testid^=\"policy-loc-\"]').click()")
        cdp.wait_for('[data-testid="loc-policy-modal"]', timeout=6.0)
        pol_reopen = cdp.eval_js("""(() => ({
            trust: document.querySelector('[data-testid="loc-def-trust-select"]')?.value || '',
            wanted: document.querySelector('[data-testid="loc-def-wanted-select"]')?.value || '',
        }))()""")
        if pol_reopen != {"trust": "semi_trusted", "wanted": "partial"}:
            raise RuntimeError(f"LocationDef trust/wanted did not round-trip on reopen: {pol_reopen}")
        cdp.click('[data-testid="loc-alias-save-btn"]')
        deadline_al = time.time() + 6.0
        while time.time() < deadline_al:
            if not cdp.eval_js("Boolean(document.querySelector('[data-testid=\"loc-policy-modal\"]'))"):
                break
            time.sleep(0.08)
        if cdp.eval_js("Boolean(document.querySelector('[data-testid=\"loc-policy-modal\"]'))"):
            raise RuntimeError("loc-policy-modal stayed open after clicking Bind Alias")
        cdp.snap("02_io_locations_desktop")

        def wait_watcher_handoff():
            deadline_wh = time.time() + 8.0
            while time.time() < deadline_wh:
                if cdp.eval_js("!document.querySelector('[data-testid=\"backoffice-sheet\"]') && Boolean(document.querySelector('[data-testid=\"cull-pick-btn\"]'))"):
                    return
                time.sleep(0.08)
            raise RuntimeError("Timed out waiting for watcher handoff to Library Cull")

        # Watchers subtab -> add & run -> auto-handoff to Library Cull
        open_backoffice_tab("io-subtab-watchers")
        cdp.click('[data-testid="watcher-open-add-btn"]')
        cdp.wait_for('[data-testid="watcher-name-input"]')
        cdp.fill('[data-testid="watcher-name-input"]', "E2ECardWatcher")
        cdp.click('[data-testid="watcher-add-btn"]')
        cdp.wait_for('[data-testid^="watcher-run-"]', timeout=8.0)
        cdp.snap("03_io_watchers_desktop")
        cdp.eval_js("document.querySelector('[data-testid^=\"watcher-run-\"]').click()")
        wait_watcher_handoff()

        # Offline -> Online destination sync via Back Office Watchers
        open_backoffice_tab("io-subtab-watchers")
        cdp.click('[data-testid="watcher-open-add-btn"]')
        cdp.wait_for('[data-testid="watcher-name-input"]')
        cdp.fill('[data-testid="watcher-name-input"]', "OfflineDestSync")
        cdp.eval_js("""(() => {
            const pickByText = (sel, needle) => {
                const el = document.querySelector(sel);
                if (!el) return;
                const opt = Array.from(el.options).find(o => o.textContent.includes(needle));
                if (opt) { el.value = opt.value; el.dispatchEvent(new Event('change', { bubbles: true })); }
            };
            pickByText('[data-testid="watcher-src-select"]', 'TestCard');
            pickByText('[data-testid="watcher-dst-select"]', 'TestOfflineDest');
            const f = document.querySelector('[data-testid="watcher-filter-select"]');
            if (f) { f.value = 'immediate'; f.dispatchEvent(new Event('change', { bubbles: true })); }
        })()""")
        cdp.click('[data-testid="watcher-add-btn"]')
        deadline_w2 = time.time() + 6.0
        while time.time() < deadline_w2:
            if cdp.eval_js("document.body.innerText.includes('OfflineDestSync')"):
                break
            time.sleep(0.08)

        def click_watcher_run(name: str):
            ok = cdp.eval_js(f"""(() => {{
                const rows = Array.from(document.querySelectorAll('tr[data-testid^="watcher-row-"]'));
                const row = rows.find(r => r.innerText.includes({json.dumps(name)}));
                const btn = row?.querySelector('[data-testid^="watcher-run-"]');
                if (!btn) return false;
                btn.click();
                return true;
            }})()""")
            if not ok:
                raise RuntimeError(f"Watcher run button not found for {name}")

        # Run 1 while offline_dst does NOT exist: must NOT create premature directory
        click_watcher_run("OfflineDestSync")
        wait_watcher_handoff()
        if offline_dst.exists():
            raise RuntimeError(f"UI Watchers created premature stub dir for offline dest: {offline_dst}")

        # Mount offline_dst -> Run 2 -> files replicate with exact byte/SHA-256 parity
        offline_dst.mkdir(parents=True, exist_ok=True)
        open_backoffice_tab("io-subtab-watchers")
        cdp.wait_for('[data-testid="watcher-open-add-btn"]')
        click_watcher_run("OfflineDestSync")
        wait_watcher_handoff()
        for fname in ("IMG_001.png", "IMG_002.png"):
            src_f = card_src / fname
            dst_f = offline_dst / fname
            if not dst_f.is_file():
                raise RuntimeError(f"UI Watcher offline->online dest sync missed {dst_f}")
            if hashlib.sha256(src_f.read_bytes()).digest() != hashlib.sha256(dst_f.read_bytes()).digest():
                raise RuntimeError(f"UI Watcher dest sync content mismatch for {fname}")
        print("  ✓ I/O Watchers: offline->online destination sync verified without premature stub dir")

        # Ingest subtab -> Plan + Start (verify Mode/Preset survive Planned/Progress SSE ticks)
        open_backoffice_tab("io-subtab-ingest")
        cdp.wait_for('[data-testid="ingest-plan-btn"]')
        cdp.eval_js("(() => { const d = document.querySelector('[data-testid=\"ingest-options-details\"]'); if (d) d.open = true; })()")
        cdp.fill('[data-testid="ingest-sources-input"]', f"file://{card_src}")
        cdp.fill('[data-testid="ingest-dests-input"]', f"file://{archive_dst}")
        cdp.eval_js("""(() => {
            const m = document.querySelector('[data-testid="ingest-mode-select"]');
            const p = document.querySelector('[data-testid="ingest-preset-select"]');
            if (m) { m.value = 'move'; m.dispatchEvent(new Event('change', { bubbles: true })); }
            if (p) { p.value = 'quiet'; p.dispatchEvent(new Event('change', { bubbles: true })); }
        })()""")
        cdp.click('[data-testid="ingest-plan-btn"]')
        cdp.wait_for('[data-testid="ingest-plan-card"]', timeout=8.0)
        ingest_sel = cdp.eval_js("""(() => ({
            mode: document.querySelector('[data-testid="ingest-mode-select"]')?.value || '',
            preset: document.querySelector('[data-testid="ingest-preset-select"]')?.value || '',
        }))()""")
        if ingest_sel != {"mode": "move", "preset": "quiet"}:
            raise RuntimeError(f"SSE Planned event reset ingest Mode/Preset selects: {ingest_sel}")
        cdp.eval_js("""(() => {
            const m = document.querySelector('[data-testid="ingest-mode-select"]');
            const p = document.querySelector('[data-testid="ingest-preset-select"]');
            if (m) { m.value = 'copy'; m.dispatchEvent(new Event('change', { bubbles: true })); }
            if (p) { p.value = 'balanced'; p.dispatchEvent(new Event('change', { bubbles: true })); }
        })()""")
        cdp.click('[data-testid="ingest-start-btn"]')
        time.sleep(0.8)
        cdp.snap("04_io_ingest_desktop")

        # Repos & Sync subtab
        open_backoffice_tab("io-subtab-repos")
        cdp.wait_for('[data-testid="cache-prune-btn"]')
        cdp.click('[data-testid="cache-prune-btn"]')
        time.sleep(0.25)
        cdp.snap("06_io_repos_desktop")
        close_backoffice()

        # Library Cull mode -> Pick + 5* + active/toolbar star sync before & after auto-advance
        open_view("catalog")
        cdp.wait_for('[data-testid="catalog-cull-tab-btn"]')
        cdp.click('[data-testid="catalog-cull-tab-btn"]')
        cdp.wait_for('[data-testid="cull-pick-btn"]')

        def assert_cull_star_sync(stage_label: str):
            sync = cdp.eval_js("""(() => {
                const strip = document.querySelector('[data-testid="cull-star-strip"]');
                const toolbarFilled = Array.from(document.querySelectorAll('[data-testid^="cull-star-"].is-filled')).length;
                const activeTile = document.querySelector('[data-testid="cull-contact-grid"] .tile.active');
                const tileTitle = activeTile?.querySelector('.tile-title')?.textContent || '';
                const tileStars = activeTile ? activeTile.querySelectorAll('.stars svg').length : -1;
                return {
                    dataRating: Number(strip?.dataset?.rating || -1),
                    toolbarFilled,
                    tileTitle,
                    tileStars,
                };
            })()""")
            if sync["tileStars"] < 0 or sync["toolbarFilled"] != sync["tileStars"] or sync["dataRating"] != sync["tileStars"]:
                raise RuntimeError(f"Cull toolbar/tile star mismatch ({stage_label}): {sync}")

        assert_cull_star_sync("initial")
        cdp.click('[data-testid="cull-pick-btn"]')
        time.sleep(0.25)
        assert_cull_star_sync("after-pick-auto-advance")
        cdp.click('[data-testid="cull-star-5"]')
        time.sleep(0.25)
        assert_cull_star_sync("after-star5-auto-advance")
        cdp.snap("05_io_cull_desktop")
        print("  ✓ Back Office I/O + Library Cull verified")

        # 4. Library View: Grid, Collapsible Inspector, Tag CRUD, Smart Collection, SEARCH_DSL, Publish + Reload Persistence
        cdp.click('[data-testid="catalog-grid-tab-btn"]')
        cdp.wait_for('[data-testid="catalog-search-input"]')
        if not cdp.eval_js("Boolean(document.querySelector('[data-testid=\"catalog-inspector\"]'))"):
            cdp.click('[data-testid="catalog-inspector-toggle"]')
            cdp.wait_for('[data-testid="catalog-inspector"]')
        cdp.click('[data-testid="inspector-rating-4"]')
        time.sleep(0.25)
        cdp.click('[data-testid="inspector-flag-pick"]')
        time.sleep(0.25)
        cdp.click('[data-testid="inspector-color-blue"]')
        time.sleep(0.25)
        cdp.fill('[data-testid="inspector-tag-input"]', "Place|Japan|Kyoto")
        cdp.click('[data-testid="inspector-add-tag-btn"]')
        time.sleep(0.4)

        # + Smart Collection 1-click button + Static Collection creation & assignment
        if not cdp.eval_js("document.body.innerText.includes('LrSelects')"):
            raise RuntimeError("Imported .lrcat collection 'LrSelects' missing in Catalog View")
        cdp.click('[data-testid="collection-new-btn"]')
        cdp.wait_for('[data-testid="collection-name-input"]')
        cdp.fill('[data-testid="collection-name-input"]', "PrintAlbum")
        cdp.click('[data-testid="collection-save-btn"]')
        deadline_col = time.time() + 6.0
        while time.time() < deadline_col:
            if cdp.eval_js("document.body.innerText.includes('PrintAlbum')"):
                break
            time.sleep(0.08)
        cdp.eval_js("""(() => {
            const sel = document.querySelector('[data-testid="inspector-collection-select"]');
            if (sel) {
                const opt = Array.from(sel.options).find(o => o.textContent.includes('PrintAlbum'));
                if (opt) { sel.value = opt.value; sel.dispatchEvent(new Event('change', { bubbles: true })); }
            }
        })()""")
        cdp.click('[data-testid="inspector-add-col-btn"]')
        time.sleep(0.4)
        cdp.eval_js("""(() => {
            const rows = Array.from(document.querySelectorAll('[data-testid^="collection-row-"]'));
            const row = rows.find(r => r.innerText.includes('PrintAlbum'));
            row?.click();
        })()""")
        time.sleep(0.35)
        col_cards = cdp.eval_js("document.querySelectorAll('[data-testid$=\"-contact-grid\"] img').length")
        if not col_cards or col_cards < 1:
            raise RuntimeError(f"Static collection PrintAlbum assignment returned {col_cards} items")
        # Toggle PrintAlbum filter back off before continuing
        cdp.eval_js("""(() => {
            const rows = Array.from(document.querySelectorAll('[data-testid^="collection-row-"]'));
            const row = rows.find(r => r.innerText.includes('PrintAlbum'));
            row?.click();
        })()""")
        time.sleep(0.3)

        cdp.fill('[data-testid="catalog-search-input"]', "rating:>=4")
        cdp.eval_js("document.querySelector('[data-testid=\"catalog-search-input\"]')?.dispatchEvent(new KeyboardEvent('keydown', { key: 'Enter', bubbles: true }))")
        time.sleep(0.3)
        # Saved View (WorkspaceDoc) creation & reload check
        cdp.click('[data-testid="saved-view-add-btn"]')
        cdp.wait_for('[data-testid="saved-view-name-input"]')
        cdp.fill('[data-testid="saved-view-name-input"]', "SelectsFourPlus")
        cdp.click('[data-testid="saved-view-save-btn"]')
        deadline_wd = time.time() + 6.0
        while time.time() < deadline_wd:
            if cdp.eval_js("Boolean(document.querySelector('[data-testid=\"saved-view-row-selectsfourplus\"]')) && !document.querySelector('[data-testid=\"saved-view-save-btn\"]')"):
                break
            time.sleep(0.08)
        if not cdp.eval_js("Boolean(document.querySelector('[data-testid=\"saved-view-row-selectsfourplus\"]'))"):
            raise RuntimeError("Saved View (WorkspaceDoc) 'SelectsFourPlus' did not render")
        rep_txt = cdp.eval_js("document.querySelector('[data-testid=\"inspector-replica-status\"]')?.innerText || ''")
        if not re.search(r"\b(copy|copies)\b", rep_txt) or ("Local" not in rep_txt and "Remote" not in rep_txt):
            raise RuntimeError(f"Inspector multi-path replica status badges invalid: {rep_txt!r}")

        cdp.click('[data-testid="smart-collection-1click-btn"]')
        cdp.wait_for('[data-testid="collection-name-input"]')
        cdp.fill('[data-testid="collection-name-input"]', "TopKyoto")
        cdp.click('[data-testid="collection-save-btn"]')
        time.sleep(0.4)
        cdp.fill('[data-testid="catalog-search-input"]', "")
        cdp.eval_js("document.querySelector('[data-testid=\"catalog-search-input\"]')?.dispatchEvent(new KeyboardEvent('keydown', { key: 'Enter', bubbles: true }))")
        time.sleep(0.3)
        cdp.snap("07_catalog_desktop")

        # Tag CRUD modal: create, rename, and negative CycleDetected (409) check
        cdp.click('[data-testid="tag-crud-open-btn"]')
        cdp.wait_for('[data-testid="tag-crud-modal"]')
        cdp.eval_js("""(() => {
            const modal = document.querySelector('[data-testid="tag-crud-modal"]');
            const ins = modal.querySelectorAll('input');
            ins[0].value = 'Place|Japan';
            ins[1].value = 'Place|Japan|Kyoto';
        })()""")
        cdp.allow_409 = True
        try:
            cdp.click('[data-testid="tag-reparent-btn"]')
            cdp.wait_for('[data-testid="catalog-error-banner"]', timeout=6.0)
            cdp.drain()
        finally:
            cdp.allow_409 = False
        cdp.eval_js("document.querySelector('[data-testid=\"catalog-error-banner\"] button')?.click(); document.querySelector('[data-testid=\"tag-crud-modal\"]')?.closest('.modal-backdrop')?.click();")
        time.sleep(0.25)

        # Verify all rendered grid thumbnails actually loaded (naturalWidth > 0)
        thumb_chk = cdp.eval_js("""(() => {
            const imgs = Array.from(document.querySelectorAll('[data-testid$="-contact-grid"] img'));
            return { total: imgs.length, broken: imgs.filter(i => !i.complete || i.naturalWidth === 0).map(i => i.alt) };
        })()""")
        if not thumb_chk or thumb_chk.get("total", 0) == 0 or thumb_chk.get("broken"):
            raise RuntimeError(f"Broken or missing thumbnails in Catalog grid: {thumb_chk}")

        # Double-click -> Detail/Edit -> <- Library back + Compare + optional Links
        cdp.eval_js("""(() => {
            const tile = document.querySelector('[data-testid="catalog-contact-grid"] .tile');
            tile?.dispatchEvent(new MouseEvent('dblclick', { bubbles: true, cancelable: true }));
        })()""")
        cdp.wait_for('[data-testid="detail-back-btn"]')
        cdp.click('[data-testid="detail-back-btn"]')
        cdp.wait_for('[data-testid="catalog-compare-tab-btn"]')
        cdp.click('[data-testid="catalog-compare-tab-btn"]')
        time.sleep(0.2)
        if cdp.eval_js("Boolean(document.querySelector('[data-testid=\"catalog-links-tab-btn\"]'))"):
            cdp.click('[data-testid="catalog-links-tab-btn"]')
            time.sleep(0.25)
        cdp.click('[data-testid="catalog-grid-tab-btn"]')
        time.sleep(0.2)

        # Publish modal (Dry Run + Execute)
        cdp.click('[data-testid="catalog-publish-btn"]')
        cdp.wait_for('[data-testid="publish-dest-input"]')
        cdp.fill('[data-testid="publish-dest-input"]', str(publish_dst))
        cdp.click('[data-testid="publish-dry-run-btn"]')
        time.sleep(0.4)
        cdp.click('[data-testid="publish-execute-btn"]')
        time.sleep(0.5)
        cdp.eval_js("document.querySelector('.modal .btn')?.click()")

        # Snapshot V8 coverage before reload, then reload persistence check
        pre_reload_js_cov = cdp.call("Profiler.takePreciseCoverage").get("result", [])
        pre_reload_css_cov = cdp.call("CSS.stopRuleUsageTracking").get("ruleUsage", [])
        cdp.call("CSS.startRuleUsageTracking")
        cdp.call("Page.reload")
        cdp.wait_for("#app-main", timeout=10.0)
        time.sleep(1.0)
        ret_lib = cdp.eval_js("""(() => {
            const nav = performance.getEntriesByType('navigation')[0];
            const res = performance.getEntriesByType('resource').filter((r) => /\\.(css|js|html)(\\?|$)/.test(r.name));
            const bytes = (nav?.encodedBodySize || nav?.transferSize || 0) + res.reduce((acc, r) => acc + (r.encodedBodySize || r.transferSize || 0), 0);
            return bytes;
        })()""")
        returning_lib_kb = ret_lib / 1024.0
        print(f"  ✓ Returning Library cold reload payload={returning_lib_kb:.2f} KB")
        cdp.wait_for('[data-testid="catalog-search-input"]')
        persisted = cdp.eval_js("document.body.innerText.includes('TopKyoto') && document.body.innerText.includes('Kyoto') && document.body.innerText.includes('SelectsFourPlus')")
        if not persisted:
            raise RuntimeError("Catalog edits/collections/Saved Views did not persist across reload")
        cdp.click('[data-testid="saved-view-row-selectsfourplus"]')
        time.sleep(0.25)
        restored_q = cdp.eval_js("document.querySelector('[data-testid=\"catalog-search-input\"]')?.value || ''")
        if restored_q != "rating:>=4":
            raise RuntimeError(f"Saved View did not restore search query across reload: {restored_q!r}")
        cdp.fill('[data-testid="catalog-search-input"]', "")
        cdp.eval_js("document.querySelector('[data-testid=\"catalog-search-input\"]')?.dispatchEvent(new KeyboardEvent('keydown', { key: 'Enter', bubbles: true }))")
        time.sleep(0.25)

        # Verify Catalog Import modal: picker (empty-dir error + AbortError cancel + valid file) and drop upload-and-ingest render new photo + thumbnail
        pre_import_count = cdp.eval_js("document.querySelectorAll('[data-testid=\"catalog-contact-grid\"] .tile').length") or 0
        cdp.click('[data-testid="catalog-import-btn"]')
        cdp.wait_for('[data-testid="import-modal"]', timeout=6.0)
        drop_png_b64 = base64.b64encode(make_scenic_png(121, 81, "landscape")).decode()

        # Exercise pickAndImport empty-folder error and AbortError cancel cleanly without HTTP errors
        cdp.eval_js("""(() => {
            window.__origShowDirPicker = window.showDirectoryPicker;
            const fakeInput = HTMLInputElement.prototype;
            window.__origWebkitDesc = Object.getOwnPropertyDescriptor(fakeInput, 'webkitdirectory');
            delete fakeInput.webkitdirectory;
            let step = 0;
            window.showDirectoryPicker = async () => {
                step += 1;
                if (step === 1) {
                    return { entries: async function* () {} };
                }
                const err = new Error('user canceled');
                err.name = 'AbortError';
                throw err;
            };
        })()""")
        cdp.click('[data-testid="import-modal-choose-folder-btn"]')
        deadline_pick_err = time.time() + 4.0
        pick_err_txt = ""
        while time.time() < deadline_pick_err:
            pick_err_txt = cdp.eval_js("document.querySelector('[data-testid=\"import-modal-result\"]')?.innerText || ''") or ""
            if pick_err_txt.startswith("Error: No supported photo files"):
                break
            time.sleep(0.08)
        if not pick_err_txt.startswith("Error: No supported photo files"):
            raise RuntimeError(f"Empty picked folder did not show inline error: {pick_err_txt!r}")
        cdp.click('[data-testid="import-modal-choose-folder-btn"]')
        time.sleep(0.15)
        cdp.eval_js("""(() => {
            if (window.__origWebkitDesc) Object.defineProperty(HTMLInputElement.prototype, 'webkitdirectory', window.__origWebkitDesc);
            if (window.__origShowDirPicker) window.showDirectoryPicker = window.__origShowDirPicker;
            else delete window.showDirectoryPicker;
        })()""")

        cdp.eval_js(f"""(() => {{
            const b64 = {json.dumps(drop_png_b64)};
            const raw = Uint8Array.from(atob(b64), c => c.charCodeAt(0));
            const file = new File([raw], 'DROP_UPLOAD_001.png', {{ type: 'image/png' }});
            const dt = new DataTransfer();
            dt.items.add(file);
            const dz = document.querySelector('[data-testid="import-modal-dropzone"]');
            dz.dispatchEvent(new DragEvent('drop', {{ bubbles: true, cancelable: true, dataTransfer: dt }}));
        }})()""")
        deadline_up = time.time() + 8.0
        thumb_ok = False
        while time.time() < deadline_up:
            has_tile = cdp.eval_js("Boolean(Array.from(document.querySelectorAll('[data-testid=\"catalog-contact-grid\"] .tile-title')).find(el => el.textContent?.includes('DROP_UPLOAD_001.png')))")
            modal_closed = cdp.eval_js("!document.querySelector('[data-testid=\"import-modal\"]')")
            thumb_ok = bool(cdp.eval_js("""(() => {
                const tile = Array.from(document.querySelectorAll('[data-testid="catalog-contact-grid"] .tile')).find(t => t.innerText.includes('DROP_UPLOAD_001.png'));
                const img = tile?.querySelector('img');
                return Boolean(img && img.complete && img.naturalWidth > 0);
            })()"""))
            if has_tile and modal_closed and thumb_ok:
                break
            time.sleep(0.1)
        post_import_count = cdp.eval_js("document.querySelectorAll('[data-testid=\"catalog-contact-grid\"] .tile').length") or 0
        if post_import_count <= pre_import_count or not thumb_ok:
            raise RuntimeError(f"Catalog browser upload import failed: pre={pre_import_count}, post={post_import_count}, thumb_ok={thumb_ok}")

        print("  ✓ Catalog View: Tag tree, Smart Collection, Saved Views (WorkspaceDoc), SEARCH_DSL, Import modal, Loupe/Compare, Publish & reload persistence verified")

        # 5. Detail / Edit View: Canvas-First 2-Column Darkroom (← Library + Stage + 280px Inspector + Pinned Footer)
        open_view("edit")
        cdp.wait_for('[data-testid="detail-back-btn"]')
        cdp.wait_for('[data-testid="edit-filmstrip"]')
        cdp.eval_js("""(() => {
            const imgs = Array.from(document.querySelectorAll('[data-testid="edit-filmstrip"] .filmstrip-item'));
            const item = imgs.find(el => (el.querySelector('img')?.alt || '').includes('IMG_005'));
            item?.click();
        })()""")
        time.sleep(0.2)
        cdp.wait_for('[data-testid="edit-slider-ev_delta"]')
        cdp.wait_for('[data-testid="edit-color-wheel"]')
        cdp.wait_for('[data-testid="edit-parade"]')

        console_geom = cdp.eval_js("""(() => {
            const ws = document.querySelector('.edit-workspace');
            const loupe = document.querySelector('.edit-workspace > .loupe-shell');
            const stage = document.querySelector('.edit-workspace .loupe-stage');
            const frame = document.querySelector('.edit-workspace .loupe-frame');
            const canvas = document.querySelector('.edit-workspace [data-testid="loupe-canvas"]');
            const consoleEl = document.querySelector('[data-testid="edit-resolve-console"]');
            const footerEl = document.querySelector('[data-testid="edit-footer"]');
            const filmEl = document.querySelector('[data-testid="edit-filmstrip"]');
            const bays = ['edit-bay-balance', 'edit-card-light', 'edit-bay-scopes']
                .map(id => document.querySelector(`[data-testid="${id}"]`)?.getBoundingClientRect());
            if (!ws || !loupe || !stage || !frame || !canvas || !consoleEl || !footerEl || !filmEl || bays.some(b => !b || b.width < 180)) {
                return 'missing Edit workspace panels';
            }
            const wr = ws.getBoundingClientRect();
            const lr = loupe.getBoundingClientRect();
            const sr = stage.getBoundingClientRect();
            const fr = frame.getBoundingClientRect();
            const cvr = canvas.getBoundingClientRect();
            const cr = consoleEl.getBoundingClientRect();
            const ftr = footerEl.getBoundingClientRect();
            const flm = filmEl.getBoundingClientRect();
            if (lr.height < 460) return `viewer height ${lr.height} < 460`;
            if (lr.width < wr.width * 0.72) return `stage width ${lr.width} < 72% of ${wr.width}`;
            if (cvr.bottom > sr.bottom + 1.5) return `canvas bottom ${cvr.bottom} overflows stage bottom (${sr.bottom})`;
            if (cvr.height > fr.height + 1.5) return `canvas height ${cvr.height} overflows frame height ${fr.height}`;
            if (cr.width > 300) return `inspector width ${cr.width} > 300`;
            if (ftr.bottom > window.innerHeight + 1) return `footer clipped bottom ${ftr.bottom} > ${window.innerHeight}`;
            if (flm.height > 60) return `filmstrip height ${flm.height} > 60`;
            if (filmEl.querySelector('[data-testid="edit-apply-batch-btn"]')) return 'Apply button leaked into filmstrip';
            const h = document.querySelector('[data-testid="edit-histogram"]')?.getBoundingClientRect();
            const p = document.querySelector('[data-testid="edit-parade"]')?.getBoundingClientRect();
            if (!h || !p || h.height < 40 || p.height < 40) return `scope canvas collapsed (h=${h?.height}, p=${p?.height})`;
            if (h.bottom > p.top + 1) return `histogram (${h.bottom}) overlaps parade (${p.top})`;
            if (ws.scrollHeight > ws.clientHeight + 1) return `workspace vertical scroll ${ws.scrollHeight} > ${ws.clientHeight}`;
            return null;
        })()""")
        if console_geom:
            raise RuntimeError(f"Edit workspace geometry check failed: {console_geom}")

        slop_chk = cdp.eval_js("""(() => {
            if (document.querySelector('.hud-pill, .tile-pill, .pro-reset-dot')) return 'legacy floating pill or reset dot present';
            const tr = document.getElementById('toast-root')?.getBoundingClientRect();
            const sc = document.querySelector('[data-testid="edit-bay-scopes"]')?.getBoundingClientRect();
            if (tr && sc && tr.width > 0 && tr.height > 0 && tr.bottom > sc.top && tr.right > sc.left) {
                return `toast-root (${tr.top}..${tr.bottom}) overlaps Scopes bay (${sc.top}..${sc.bottom})`;
            }
            return null;
        })()""")
        if slop_chk:
            raise RuntimeError(f"Studio craft anti-slop check failed: {slop_chk}")

        def run_ui_export(dest_dir: pathlib.Path, fmt: str):
            cdp.click('[data-testid="edit-export-btn"]')
            cdp.wait_for('[data-testid="edit-export-modal"]')
            cdp.fill('[data-testid="edit-export-dest-input"]', str(dest_dir))
            cdp.eval_js(f"""(() => {{
                const s = document.querySelector('[data-testid="edit-export-format-select"]');
                if (s) {{ s.value = {json.dumps(fmt)}; s.dispatchEvent(new Event('change', {{ bubbles: true }})); }}
            }})()""")
            cdp.click('[data-testid="edit-export-run-btn"]')
            deadline_exp = time.time() + 8.0
            summary_txt = ""
            while time.time() < deadline_exp:
                summary_txt = cdp.eval_js("document.querySelector('[data-testid=\"edit-export-summary\"]')?.innerText || ''") or ""
                if "Exported 1 file" in summary_txt:
                    break
                if summary_txt.startswith("Error:"):
                    raise RuntimeError(f"Edit Export failed ({fmt}): {summary_txt}")
                time.sleep(0.1)
            if "Exported 1 file" not in summary_txt:
                raise RuntimeError(f"Edit Export timed out ({fmt}): summary={summary_txt!r}")
            cdp.eval_js("document.querySelector('[data-testid=\"edit-export-modal\"] button[aria-label=\"Close modal\"]')?.click()")
            return sorted(p for p in dest_dir.rglob("*") if p.is_file() and p.suffix.lower() in (".jpg", ".jpeg", ".png", ".tif", ".tiff"))

        # Export unedited baseline PNG before adjusting sliders
        base_png_files = run_ui_export(tmp_root / "export_base_png", "png")
        if not base_png_files or not base_png_files[0].read_bytes().startswith(b"\x89PNG\r\n\x1a\n"):
            raise RuntimeError(f"Baseline PNG export invalid: {base_png_files}")

        # Reverse sync check: slider wb_temp_k -> wheel puck & readout
        cdp.fill('[data-testid="edit-slider-wb_temp_k"]', "4200")
        time.sleep(0.1)
        rev_wb = cdp.eval_js("""(() => ({
            cx: Number(document.querySelector('.color-wheel-puck')?.getAttribute('cx') || 80),
            txt: document.querySelector('[data-testid="edit-bay-balance"]')?.textContent || '',
        }))()""")
        if rev_wb["cx"] >= 79 or "4200K" not in rev_wb["txt"]:
            raise RuntimeError(f"Slider -> Color Wheel reverse sync failed: {rev_wb}")

        # Drag 2D Color Balance Wheel and verify bi-directional sync with wb_temp_k / wb_tint sliders
        wheel_rect = cdp.eval_js("""(() => {
            const r = document.querySelector('[data-testid="edit-color-wheel"]')?.getBoundingClientRect();
            return r ? { x: r.left, y: r.top, w: r.width, h: r.height } : null;
        })()""")
        if not wheel_rect or wheel_rect["w"] < 80:
            raise RuntimeError(f"Invalid color wheel rect: {wheel_rect}")
        wx0 = wheel_rect["x"] + wheel_rect["w"] * 0.5
        wy0 = wheel_rect["y"] + wheel_rect["h"] * 0.5
        wx1 = wheel_rect["x"] + wheel_rect["w"] * 0.78
        wy1 = wheel_rect["y"] + wheel_rect["h"] * 0.28
        cdp.call("Input.dispatchMouseEvent", {"type": "mousePressed", "x": wx0, "y": wy0, "button": "left", "clickCount": 1})
        cdp.call("Input.dispatchMouseEvent", {"type": "mouseMoved", "x": wx1, "y": wy1, "button": "left"})
        cdp.call("Input.dispatchMouseEvent", {"type": "mouseReleased", "x": wx1, "y": wy1, "button": "left", "clickCount": 1})
        time.sleep(0.25)
        synced_wb = cdp.eval_js("""(() => ({
            temp: Number(document.querySelector('[data-testid="edit-slider-wb_temp_k"]')?.value || 0),
            tint: Number(document.querySelector('[data-testid="edit-slider-wb_tint"]')?.value || 0),
            mod: document.querySelector('.color-wheel-wrap')?.dataset.modified || '',
        }))()""")
        if synced_wb["temp"] <= 5500 or synced_wb["tint"] <= 0 or synced_wb["mod"] != "true":
            raise RuntimeError(f"Color Balance Wheel failed to sync wb_temp_k/wb_tint: {synced_wb}")

        cdp.fill('[data-testid="edit-slider-ev_delta"]', "0.75")
        cdp.fill('[data-testid="edit-slider-highlights"]', "-25")
        cdp.fill('[data-testid="edit-slider-shadows"]', "30")
        cdp.fill('[data-testid="edit-slider-whites"]', "15")
        cdp.fill('[data-testid="edit-slider-blacks"]', "-12")
        time.sleep(0.5)
        parade_ok = cdp.eval_js("""(() => {
            const c = document.querySelector('[data-testid="edit-parade"]');
            if (!c) return false;
            const ctx = c.getContext('2d');
            if (!ctx) return false;
            const d = ctx.getImageData(0, 0, c.width, c.height).data;
            const colW = Math.floor(c.width / 3);
            const cols = [0, 0, 0];
            for (let y = 17; y < c.height; y++) {
                for (let x = 0; x < c.width; x++) {
                    const idx = (y * c.width + x) * 4;
                    const mx = Math.max(d[idx], d[idx + 1], d[idx + 2]);
                    const mn = Math.min(d[idx], d[idx + 1], d[idx + 2]);
                    if (d[idx + 3] > 20 && mx - mn > 30) {
                        cols[Math.min(2, Math.floor(x / colW))]++;
                    }
                }
            }
            return cols[0] > 15 && cols[1] > 15 && cols[2] > 15;
        })()""")
        if not parade_ok:
            raise RuntimeError("RGB Parade canvas did not render chromatic waveform pixels across R, G, and B channels")
        hist_preview_sig = cdp.eval_js("""(() => {
            const h = document.querySelector('[data-testid="edit-histogram"]');
            const ctx = h?.getContext('2d');
            if (!ctx) return '';
            const d = ctx.getImageData(0, 0, h.width, h.height).data;
            let acc = 0;
            for (let i = 0; i < d.length; i += 31) acc = (acc * 31 + d[i]) >>> 0;
            return String(acc);
        })()""")
        cdp.snap("08_edit_desktop")

        # Verify stylesheet cascade order (styles.css -> photo.css -> edit.css), real FIT/1:1/2:1 zoom, and real pixel Clipping overlay
        css_order = cdp.eval_js("Array.from(document.querySelectorAll('link[rel=\"stylesheet\"]')).map(l => l.getAttribute('href'))")
        if css_order != ["./styles.css", "./photo.css", "./edit.css"]:
            raise RuntimeError(f"Unexpected CSS cascade order in Edit: {css_order}")
        fit_dim = cdp.eval_js("""(() => {
            const c = document.querySelector('[data-testid="loupe-canvas"]');
            const r = c?.getBoundingClientRect();
            return { z: c?.dataset?.zoomMode || '', cw: c?.width || 0, rw: Math.round(r?.width || 0) };
        })()""")
        cdp.click('[data-testid="loupe-zoom-hud"] [data-zoom="1:1"]')
        time.sleep(0.25)
        z1_dim = cdp.eval_js("""(() => {
            const c = document.querySelector('[data-testid="loupe-canvas"]');
            const r = c?.getBoundingClientRect();
            return { z: c?.dataset?.zoomMode || '', cw: c?.width || 0, rw: Math.round(r?.width || 0) };
        })()""")
        cdp.click('[data-testid="loupe-zoom-hud"] [data-zoom="2:1"]')
        time.sleep(0.25)
        z2_dim = cdp.eval_js("""(() => {
            const c = document.querySelector('[data-testid="loupe-canvas"]');
            const r = c?.getBoundingClientRect();
            return { z: c?.dataset?.zoomMode || '', cw: c?.width || 0, rw: Math.round(r?.width || 0) };
        })()""")
        cdp.click('[data-testid="loupe-zoom-hud"] [data-zoom="fit"]')
        time.sleep(0.25)
        if z1_dim["z"] != "1:1" or z2_dim["z"] != "2:1" or z1_dim["rw"] == fit_dim["rw"] or z2_dim["rw"] <= z1_dim["rw"]:
            raise RuntimeError(f"Edit FIT/1:1/2:1 zoom did not change rendered dimensions honestly: fit={fit_dim} 1:1={z1_dim} 2:1={z2_dim}")
        prev_ev = cdp.eval_js("document.querySelector('[data-testid=\"edit-slider-ev_delta\"]')?.value || '0'")
        prev_wh = cdp.eval_js("document.querySelector('[data-testid=\"edit-slider-whites\"]')?.value || '0'")
        cdp.fill('[data-testid="edit-slider-ev_delta"]', "3.50")
        cdp.fill('[data-testid="edit-slider-whites"]', "100")
        time.sleep(0.5)
        cdp.click('[data-testid="loupe-overlay-hud"] button:nth-child(2)')
        deadline_clip = time.time() + 4.0
        clip_chk = None
        while time.time() < deadline_clip:
            clip_chk = cdp.eval_js("""(() => {
                const c = document.querySelector('[data-testid="loupe-canvas"]');
                const ctx = c?.getContext('2d');
                if (!c || !ctx || c.dataset.clipHighlights === undefined) return null;
                const d = ctx.getImageData(0, 0, c.width, c.height).data;
                let redClip = 0;
                for (let i = 0; i < d.length; i += 4) {
                    if (d[i] === 248 && d[i + 1] === 64 && d[i + 2] === 64) redClip++;
                }
                return { hiAttr: Number(c.dataset.clipHighlights || 0), redClip };
            })()""")
            if clip_chk and clip_chk["hiAttr"] > 0 and clip_chk["redClip"] > 0:
                break
            time.sleep(0.1)
        if not clip_chk or clip_chk["hiAttr"] <= 0 or clip_chk["redClip"] <= 0:
            raise RuntimeError(f"Edit Clip mode did not render real pixel-level highlight clipping overlay: {clip_chk}")
        cdp.click('[data-testid="loupe-overlay-hud"] button:nth-child(2)')
        cdp.fill('[data-testid="edit-slider-ev_delta"]', str(prev_ev))
        cdp.fill('[data-testid="edit-slider-whites"]', str(prev_wh))
        time.sleep(0.4)

        cdp.click('[data-testid="edit-apply-batch-btn"]')
        time.sleep(0.4)
        cdp.click('[data-testid="edit-auto-level-btn"]')
        time.sleep(0.35)
        auto_wb_chk = cdp.eval_js("""(() => ({
            temp: Number(document.querySelector('[data-testid="edit-slider-wb_temp_k"]')?.value || 0),
            cx: Number(document.querySelector('.color-wheel-puck')?.getAttribute('cx') || 0),
        }))()""")
        if auto_wb_chk["cx"] <= 0 or auto_wb_chk["temp"] < 2000:
            raise RuntimeError(f"Auto-level did not keep Color Balance Wheel valid: {auto_wb_chk}")
        cdp.click('[data-testid="edit-tool-curve"]')
        cdp.wait_for('[data-testid="edit-card-curve"]')
        cdp.fill('[data-testid="edit-slider-curve_shadow"]', "0.45")
        cdp.fill('[data-testid="edit-slider-curve_highlight"]', "0.88")
        time.sleep(0.4)
        cdp.click('[data-testid="edit-apply-batch-btn"]')
        time.sleep(0.35)
        cdp.click('[data-testid="edit-tool-adjust"]')
        cdp.wait_for('[data-testid="edit-slider-ev_delta"]')
        cdp.fill('[data-testid="edit-slider-ev_delta"]', "1.15")
        edit_png_files = run_ui_export(tmp_root / "export_edit_png", "png")
        edit_jpg_files = run_ui_export(tmp_root / "export_edit_jpg", "jpeg")
        edit_tif_files = run_ui_export(tmp_root / "export_edit_tif", "tiff")
        if not edit_png_files or not edit_png_files[0].read_bytes().startswith(b"\x89PNG\r\n\x1a\n"):
            raise RuntimeError(f"Edited PNG export invalid: {edit_png_files}")
        if not edit_jpg_files or not edit_jpg_files[0].read_bytes().startswith(b"\xff\xd8\xff"):
            raise RuntimeError(f"Edited JPEG export invalid: {edit_jpg_files}")
        tif_hdr = edit_tif_files[0].read_bytes()[:4] if edit_tif_files else b""
        if not edit_tif_files or tif_hdr not in (b"II*\x00", b"MM\x00*"):
            raise RuntimeError(f"Edited TIFF export invalid: {edit_tif_files} hdr={tif_hdr!r}")
        base_b64 = base64.b64encode(base_png_files[0].read_bytes()).decode("ascii")
        edit_b64 = base64.b64encode(edit_png_files[0].read_bytes()).decode("ascii")
        px_diff = cdp.eval_js(f"""(async () => {{
            const load = (src) => new Promise((res, rej) => {{
                const img = new Image();
                img.onload = () => {{
                    const c = document.createElement('canvas');
                    c.width = img.width; c.height = img.height;
                    const ctx = c.getContext('2d');
                    ctx.drawImage(img, 0, 0);
                    res({{ w: img.width, h: img.height, d: ctx.getImageData(0, 0, img.width, img.height).data }});
                }};
                img.onerror = rej;
                img.src = src;
            }});
            const a = await load('data:image/png;base64,{base_b64}');
            const b = await load('data:image/png;base64,{edit_b64}');
            if (a.w !== b.w || a.h !== b.h || a.d.length === 0) return {{ ok: false, reason: 'dim mismatch' }};
            let diffSum = 0, changed = 0;
            for (let i = 0; i < a.d.length; i += 4) {{
                const dr = Math.abs(a.d[i] - b.d[i]) + Math.abs(a.d[i+1] - b.d[i+1]) + Math.abs(a.d[i+2] - b.d[i+2]);
                if (dr > 3) changed++;
                diffSum += dr;
            }}
            return {{ ok: changed > 100 && (diffSum / (a.d.length / 4)) > 3.0, changed, meanDiff: diffSum / (a.d.length / 4) }};
        }})()""")
        if not px_diff or not px_diff.get("ok"):
            raise RuntimeError(f"Exported edited PNG did not differ from baseline PNG: {px_diff}")
        cdp.click('[data-testid="edit-tool-crop"]')
        cdp.wait_for('[data-testid="edit-crop-apply-btn"]')
        cdp.click('[data-testid="edit-crop-apply-btn"]')
        time.sleep(0.3)
        cdp.click('[data-testid="edit-tool-looks"]')
        cdp.wait_for('[data-testid="edit-match-look-btn"]')
        cdp.click('[data-testid="edit-match-look-btn"]')
        time.sleep(0.3)
        cdp.click('[data-testid="edit-tool-history"]')
        cdp.wait_for('[data-testid="edit-card-history"]')
        undo_tid = cdp.eval_js("document.querySelector('[data-testid^=\"edit-undo-batch-\"]')?.getAttribute('data-testid') || ''")
        if not undo_tid:
            raise RuntimeError("Missing edit-undo-batch button in History")
        cdp.click(f'[data-testid="{undo_tid}"]')
        deadline_undo = time.time() + 8.0
        while time.time() < deadline_undo:
            if not cdp.eval_js(f"Boolean(document.querySelector('[data-testid=\"{undo_tid}\"]'))"):
                break
            time.sleep(0.1)
        time.sleep(0.15)
        cdp.click('[data-testid="edit-tool-adjust"]')
        cdp.wait_for('[data-testid="edit-slider-ev_delta"]')
        cdp.click('[data-testid="edit-reset-btn"]')
        time.sleep(0.35)
        reset_wb = cdp.eval_js("""(() => {
            const h = document.querySelector('[data-testid="edit-histogram"]');
            const ctx = h?.getContext('2d');
            let acc = 0;
            if (ctx) {
                const d = ctx.getImageData(0, 0, h.width, h.height).data;
                for (let i = 0; i < d.length; i += 31) acc = (acc * 31 + d[i]) >>> 0;
            }
            return {
                temp: Number(document.querySelector('[data-testid="edit-slider-wb_temp_k"]')?.value || 0),
                tint: Number(document.querySelector('[data-testid="edit-slider-wb_tint"]')?.value || 0),
                mod: document.querySelector('.color-wheel-wrap')?.dataset.modified || '',
                histSig: String(acc),
            };
        })()""")
        if reset_wb["temp"] != 5500 or reset_wb["tint"] != 0 or reset_wb["mod"] != "false":
            raise RuntimeError(f"Edit Reset did not reset Color Balance Wheel: {reset_wb}")
        if reset_wb["histSig"] == hist_preview_sig:
            raise RuntimeError(f"Histogram remained stale after Edit Reset ({reset_wb['histSig']} == {hist_preview_sig})")

        # Narrow desktop (1024x768) Scopes tab check (no stolen canvases)
        cdp.call("Emulation.setDeviceMetricsOverride", {"width": 1024, "height": 768, "deviceScaleFactor": 1, "mobile": False})
        time.sleep(0.2)
        cdp.click('[data-testid="edit-tool-scopes"]')
        cdp.wait_for('[data-testid="edit-parade"]')
        time.sleep(0.3)
        narrow_scopes = cdp.eval_js("""(() => {
            const h = document.querySelector('[data-testid="edit-histogram"]')?.getBoundingClientRect();
            const p = document.querySelector('[data-testid="edit-parade"]')?.getBoundingClientRect();
            return { hw: h?.width || 0, hh: h?.height || 0, pw: p?.width || 0, ph: p?.height || 0 };
        })()""")
        if narrow_scopes["hw"] < 100 or narrow_scopes["hh"] < 40 or narrow_scopes["pw"] < 100 or narrow_scopes["ph"] < 40:
            raise RuntimeError(f"Narrow-desktop Scopes tab empty or stolen canvases: {narrow_scopes}")
        cdp.call("Emulation.setDeviceMetricsOverride", {"width": 1440, "height": 900, "deviceScaleFactor": 1, "mobile": False})
        time.sleep(0.2)
        cdp.eval_js("document.querySelector('[data-testid=\"edit-filmstrip\"]')?.offsetHeight")
        film_chk = cdp.eval_js("""(() => {
            const imgs = Array.from(document.querySelectorAll('[data-testid="edit-filmstrip"] img'));
            return { total: imgs.length, broken: imgs.filter(i => !i.complete || i.naturalWidth === 0).map(i => i.alt) };
        })()""")
        if not film_chk or film_chk.get("total", 0) == 0 or film_chk.get("broken"):
            raise RuntimeError(f"Broken or missing thumbnails in Edit filmstrip: {film_chk}")

        # Verify Edit export-preset WorkspaceDoc survives page reload
        cdp.call("Page.reload")
        cdp.wait_for("#app-main", timeout=10.0)
        time.sleep(0.8)
        open_view("edit")
        cdp.wait_for('[data-testid="edit-export-btn"]')
        cdp.click('[data-testid="edit-export-btn"]')
        cdp.wait_for('[data-testid="edit-export-format-select"]')
        saved_fmt = cdp.eval_js("document.querySelector('[data-testid=\"edit-export-format-select\"]')?.value || ''")
        if saved_fmt != "tiff":
            raise RuntimeError(f"Edit export-preset WorkspaceDoc did not persist across reload: got {saved_fmt!r}, expected 'tiff'")
        cdp.eval_js("document.querySelector('[data-testid=\"edit-export-modal\"]')?.closest('.modal-backdrop')?.click()")
        time.sleep(0.2)

        # Apply an edit on IMG_003.png from server as well so two assets have batch conflicts
        cdp.eval_js("""(() => {
            const imgs = Array.from(document.querySelectorAll('[data-testid="edit-filmstrip"] .filmstrip-item'));
            const item = imgs.find(el => (el.querySelector('img')?.alt || '').includes('IMG_003')) || imgs[1];
            item?.click();
        })()""")
        time.sleep(0.25)
        cdp.fill('[data-testid="edit-slider-ev_delta"]', "0.55")
        cdp.click('[data-testid="edit-apply-batch-btn"]')
        time.sleep(0.35)

        # Spawn 2 concurrent clones pushing conflicting EditRecipes (creates 3-head conflict on IMG_005 + batch conflict on IMG_003)
        rep_b = tmp_root / "rep_b.sqlite"
        rep_c = tmp_root / "rep_c.sqlite"
        subprocess.run([MUD_BIN, "lib", "init", f"file://{conflict_hub}", str(rep_b), "--actor", "actor-b"], env=env, check=True, stdout=subprocess.PIPE, stderr=subprocess.PIPE)
        subprocess.run([MUD_BIN, "lib", "init", f"file://{conflict_hub}", str(rep_c), "--actor", "actor-c"], env=env, check=True, stdout=subprocess.PIPE, stderr=subprocess.PIPE)
        subprocess.run([MUD_BIN, "edit", "apply", "--library", str(rep_b), "--query", "IMG_005 OR IMG_003", "--ev", "1.45", "--contrast", "40", "-y"], env=env, check=True, stdout=subprocess.PIPE, stderr=subprocess.PIPE)
        subprocess.run([MUD_BIN, "lib", "--library", str(rep_b), "sync", "--push", "origin"], env=env, check=True, stdout=subprocess.PIPE, stderr=subprocess.PIPE)
        subprocess.run([MUD_BIN, "edit", "apply", "--library", str(rep_c), "--query", "IMG_005", "--ev", "-1.1", "--wb-temp", "3600", "-y"], env=env, check=True, stdout=subprocess.PIPE, stderr=subprocess.PIPE)
        subprocess.run([MUD_BIN, "lib", "--library", str(rep_c), "sync", "--push", "origin"], env=env, check=True, stdout=subprocess.PIPE, stderr=subprocess.PIPE)

        # Sync via Back Office -> Sync (must complete silently with zero modals)
        open_backoffice_tab("io-subtab-repos")
        cdp.wait_for('[data-testid="repos-sync-all-btn"]')
        cdp.click('[data-testid="repos-sync-all-btn"]')
        time.sleep(0.2)
        deadline_sync = time.time() + 10.0
        while time.time() < deadline_sync:
            if cdp.eval_js("Boolean(document.querySelector('[data-testid=\"repos-sync-all-btn\"]:not(:disabled)')) && document.querySelector('#activity-rail')?.hidden"):
                break
            time.sleep(0.1)
        time.sleep(0.2)
        if cdp.eval_js("Boolean(document.querySelector('.modal-card'))"):
            raise RuntimeError("Sync raised a blocking modal instead of surfacing conflicts calmly")
        close_backoffice()

        # Jump from Detail/Edit -> History -> Compare A / B on IMG_005
        open_view("edit")
        cdp.wait_for('[data-testid="edit-filmstrip"]')
        cdp.eval_js("""(() => {
            const imgs = Array.from(document.querySelectorAll('[data-testid="edit-filmstrip"] .filmstrip-item'));
            const item = imgs.find(el => (el.querySelector('img')?.alt || '').includes('IMG_005')) || imgs[0];
            item?.click();
        })()""")
        cdp.wait_for('[data-testid="edit-variant-select"]', timeout=6.0)
        var_opts = cdp.eval_js("Array.from(document.querySelector('[data-testid=\"edit-variant-select\"]')?.options || []).map(o => o.textContent)")
        if not var_opts or not any("alternate" in o for o in var_opts):
            raise RuntimeError(f"Edit variant selector missing alternate count on conflicted asset: {var_opts}")
        cdp.click('[data-testid="edit-tool-history"]')
        cdp.wait_for('[data-testid="edit-conflict-compare-btn"]')
        cdp.click('[data-testid="edit-conflict-compare-btn"]')
        cdp.wait_for('[data-testid="conflict-compare-view"]', timeout=8.0)

        # Wait for both POST /api/edit/preview data URLs and verify they are distinct
        deadline_prev = time.time() + 8.0
        srcs = []
        while time.time() < deadline_prev:
            srcs = cdp.eval_js("Array.from(document.querySelectorAll('[data-testid=\"conflict-compare-view\"] img.compare-media')).map(i => i.src)")
            if len(srcs) == 2 and srcs[0].startswith("data:image/") and srcs[1].startswith("data:image/") and srcs[0] != srcs[1]:
                break
            time.sleep(0.1)
        if len(srcs) != 2 or not srcs[0].startswith("data:image/") or not srcs[1].startswith("data:image/") or srcs[0] == srcs[1]:
            raise RuntimeError(f"Conflict CompareView did not render distinct left/right preview images: {srcs}")

        step1 = cdp.eval_js("document.querySelector('[data-testid=\"conflict-step-label\"]')?.textContent || ''")
        if step1 != "1 of 3":
            dbg = cdp.eval_js("""(async () => {
                const r = await fetch('/api/catalog/conflicts');
                return await r.json();
            })()""")
            raise RuntimeError(f"Expected 3-head+batch conflict step '1 of 3', got {step1!r} (conflicts={dbg!r}, var_opts={var_opts!r})")
        cdp.click('[data-testid="conflict-next-btn"]')
        time.sleep(0.25)
        step2 = cdp.eval_js("document.querySelector('[data-testid=\"conflict-step-label\"]')?.textContent || ''")
        if step2 != "2 of 3":
            raise RuntimeError(f"Conflict stepping stuck (expected '2 of 3', got {step2!r})")
        cdp.snap("07b_conflict_compare_desktop")

        # Resolve the non-batch head (2 of 3) via Keep Both, leaving the 2-asset actor-b batch intact
        cdp.click('[data-testid="conflict-keep-both-btn"]')
        deadline_kb = time.time() + 6.0
        while time.time() < deadline_kb:
            if cdp.eval_js("(document.querySelector('[data-testid=\"conflict-step-label\"]')?.textContent || '').endsWith('of 2')"):
                break
            time.sleep(0.1)
        if not cdp.eval_js("(document.querySelector('[data-testid=\"conflict-step-label\"]')?.textContent || '').endsWith('of 2')"):
            lbl = cdp.eval_js("document.querySelector('[data-testid=\"conflict-step-label\"]')?.textContent || ''")
            raise RuntimeError(f"Expected conflict step '... of 2' after Keep Both on non-batch conflict, got {lbl!r}")

        # Resolve BOTH remaining actor-b batch conflicts (across IMG_005 & IMG_003) with one batch click
        batch_btn = cdp.eval_js("""(() => {
            if (document.querySelector('[data-testid="conflict-batch-keep-b-btn"]')) return '[data-testid="conflict-batch-keep-b-btn"]';
            if (document.querySelector('[data-testid="conflict-batch-keep-a-btn"]')) return '[data-testid="conflict-batch-keep-a-btn"]';
            return '';
        })()""")
        if not batch_btn:
            raise RuntimeError("Missing batch Apply A/B button for the 2-asset actor-b conflict batch")
        cdp.click(batch_btn)
        deadline_res = time.time() + 8.0
        while time.time() < deadline_res:
            if cdp.eval_js("Boolean(document.querySelector('[data-testid=\"catalog-search-input\"]')) && !document.querySelector('[data-testid=\"catalog-conflicts-tab-btn\"]')"):
                break
            time.sleep(0.1)
        if not cdp.eval_js("Boolean(document.querySelector('[data-testid=\"catalog-search-input\"]')) && !document.querySelector('[data-testid=\"catalog-conflicts-tab-btn\"]')"):
            raise RuntimeError("Conflicts view/tab remained after single batch-resolve click")
        print("  ✓ Edit View: live preview, histogram, auto-level, crop, match-look, apply, undo, export-preset & CompareView 3-head/batch conflict resolution verified")

        # 6. People Inside Contact View Sidebar & Detail/Edit Faces tab: Add Face Box, split, rename, & sidebar filter
        cdp.wait_for('[data-testid="people-sidebar-card"]')
        cdp.click('[data-testid="people-manage-btn"]')
        cdp.wait_for('[data-testid="people-add-face-toggle"]')
        cdp.fill('[data-testid="people-region-person-id"]', "alice")
        cdp.click('[data-testid="people-add-face-toggle"]')
        time.sleep(0.2)
        box = cdp.eval_js("""(() => {
            const ov = document.querySelector('[data-testid="face-overlay"]');
            if (!ov) return null;
            const r = ov.getBoundingClientRect();
            return { x: r.left, y: r.top, w: r.width, h: r.height };
        })()""")
        if box and box["w"] > 10 and box["h"] > 10:
            x1, y1 = box["x"] + box["w"] * 0.25, box["y"] + box["h"] * 0.25
            x2, y2 = box["x"] + box["w"] * 0.65, box["y"] + box["h"] * 0.65
            cdp.call("Input.dispatchMouseEvent", {"type": "mousePressed", "x": x1, "y": y1, "button": "left", "clickCount": 1})
            cdp.call("Input.dispatchMouseEvent", {"type": "mouseMoved", "x": x2, "y": y2, "button": "left"})
            cdp.call("Input.dispatchMouseEvent", {"type": "mouseReleased", "x": x2, "y": y2, "button": "left", "clickCount": 1})
            time.sleep(0.5)
            cdp.wait_for('[data-testid="people-split-btn"]', timeout=6.0)
            cdp.fill('[data-testid="people-split-name"]', "Bob Split")
            cdp.click('[data-testid="people-split-btn"]')
            deadline_sp = time.time() + 6.0
            while time.time() < deadline_sp:
                if cdp.eval_js("document.body.innerText.includes('Bob Split')"):
                    break
                time.sleep(0.1)
            cdp.wait_for('[data-testid^="person-rename-btn-"]', timeout=6.0)
            cdp.eval_js("""(() => {
                const inp = document.querySelector('[data-testid^="person-name-input-"]');
                const btn = document.querySelector('[data-testid^="person-rename-btn-"]');
                if (inp && btn) {
                    inp.value = 'Bob Renamed';
                    inp.dispatchEvent(new Event('input', { bubbles: true }));
                    btn.click();
                }
            })()""")
            deadline_rn = time.time() + 5.0
            while time.time() < deadline_rn:
                if cdp.eval_js("document.body.innerText.includes('Bob Renamed')"):
                    break
                time.sleep(0.1)
            if not cdp.eval_js("document.body.innerText.includes('Bob Renamed')"):
                toasts = cdp.eval_js("Array.from(document.querySelectorAll('.toast')).map(e => e.textContent)")
                raise RuntimeError(f"Person rename did not update UI (toasts={toasts!r}, net={cdp.network_failures!r})")
        cdp.snap("09_people_desktop")
        # Verify sidebar person filter (count=1 + Detail/Edit <- Library + mutation preservation) -> All Photos -> Detail/Edit Faces & Info tabs
        cdp.wait_for('[data-testid^="person-sidebar-row-"]')
        cdp.eval_js("Array.from(document.querySelectorAll('[data-testid^=\"person-sidebar-row-\"]')).find((el) => (el.textContent || '').includes('Bob Renamed'))?.click()")
        cdp.wait_for('[data-testid="catalog-contact-grid"]')
        time.sleep(0.3)
        pf1 = cdp.eval_js("""(() => {
            const tiles = Array.from(document.querySelectorAll('[data-testid="catalog-contact-grid"] .tile'));
            return {
                ctx: document.querySelector('[data-testid="header-context"]')?.textContent || '',
                n: tiles.length,
                first: tiles[0]?.textContent || '',
            };
        })()""")
        if 'Bob Renamed' not in pf1['ctx'] or pf1['n'] != 1 or 'IMG_005.png' not in pf1['first']:
            raise RuntimeError(f"Sidebar person filter mismatch: {pf1}")
        # Roundtrip Detail/Edit -> <- Library must preserve person filter
        open_view("edit")
        cdp.click('[data-testid="detail-back-btn"]')
        cdp.wait_for('[data-testid="catalog-contact-grid"]')
        time.sleep(0.3)
        pf2 = cdp.eval_js("""(() => ({
            ctx: document.querySelector('[data-testid="header-context"]')?.textContent || '',
            n: document.querySelectorAll('[data-testid="catalog-contact-grid"] .tile').length,
        }))()""")
        if 'Bob Renamed' not in pf2['ctx'] or pf2['n'] != 1:
            raise RuntimeError(f"<- Library lost Bob Renamed filter: {pf2}")
        # Mutating rating while person-filtered must preserve person:"Bob Renamed"
        cdp.call("Input.dispatchKeyEvent", {"type": "keyDown", "key": "4", "code": "Digit4", "windowsVirtualKeyCode": 52})
        time.sleep(0.4)
        pf3 = cdp.eval_js("""(() => ({
            ctx: document.querySelector('[data-testid="header-context"]')?.textContent || '',
            n: document.querySelectorAll('[data-testid="catalog-contact-grid"] .tile').length,
        }))()""")
        if 'Bob Renamed' not in pf3['ctx'] or pf3['n'] != 1:
            raise RuntimeError(f"Rating mutation lost Bob Renamed filter: {pf3}")
        cdp.click('[data-testid="catalog-all-photos-btn"]')
        time.sleep(0.25)
        open_view("edit")
        cdp.click('[data-testid="edit-tool-info"]')
        cdp.wait_for('[data-testid="edit-card-info"]')
        cdp.click('[data-testid="edit-tool-faces"]')
        cdp.wait_for('[data-testid="edit-card-faces"]')
        # Escape returns from Detail/Edit to Contact View
        cdp.call("Input.dispatchKeyEvent", {"type": "keyDown", "key": "Escape", "code": "Escape", "windowsVirtualKeyCode": 27})
        cdp.wait_for('[data-testid="view-catalog"]')
        print("  ✓ People in Contact sidebar & Detail/Edit Faces/Info tabs verified")

        # 7. Searchable Collapsed-by-Default Settings (Mod+,) + Keyboard Shortcuts + Theme + Config
        cdp.call("Input.dispatchKeyEvent", {"type": "keyDown", "key": ",", "code": "Comma", "windowsVirtualKeyCode": 188, "modifiers": 2})
        cdp.wait_for('[data-testid="backoffice-sheet"]')
        time.sleep(0.25)
        settings_init = cdp.eval_js("""(() => {
            const secs = Array.from(document.querySelectorAll('.settings-section'));
            return {
                count: secs.length,
                allCollapsed: secs.length >= 7 && secs.every(d => !d.open),
                searchFocused: document.activeElement?.dataset?.testid === 'settings-search-input',
            };
        })()""")
        if not settings_init.get("allCollapsed") or not settings_init.get("searchFocused"):
            raise RuntimeError(f"Mod+, Settings open check failed (expected collapsed & search focused): {settings_init}")
        cdp.snap("10a_settings_collapsed_desktop")
        # Live Search auto-expands matching sections
        cdp.fill('[data-testid="settings-search-input"]', "shortcut")
        time.sleep(0.15)
        kb_chk = cdp.eval_js("""(() => ({
            kbOpen: Boolean(document.querySelector('[data-testid="settings-section-keyboard"]')?.open),
            appPresent: Boolean(document.querySelector('[data-testid="settings-section-appearance"]')),
            hasModShortcut: (document.querySelector('[data-testid="settings-keyboard-table"]')?.innerText || '').includes('Ctrl+,'),
        }))()""")
        if not kb_chk.get("kbOpen") or kb_chk.get("appPresent") or not kb_chk.get("hasModShortcut"):
            raise RuntimeError(f"Settings search for 'shortcut' failed: {kb_chk}")
        for q_term, sec_id in (("location", "settings-section-locations"), ("sync", "settings-section-repos")):
            cdp.fill('[data-testid="settings-search-input"]', q_term)
            time.sleep(0.12)
            if not cdp.eval_js(f"Boolean(document.querySelector('[data-testid=\"{sec_id}\"]')?.open)"):
                raise RuntimeError(f"Settings search for {q_term!r} did not auto-expand {sec_id}")
        # Verify Meta+, (Cmd+,) also opens Settings cleanly
        close_backoffice()
        cdp.call("Input.dispatchKeyEvent", {"type": "keyDown", "key": ",", "code": "Comma", "windowsVirtualKeyCode": 188, "modifiers": 4})
        cdp.wait_for('[data-testid="backoffice-sheet"]')
        cdp.fill('[data-testid="settings-search-input"]', "daylight")
        time.sleep(0.15)
        cdp.wait_for('[data-testid="settings-theme-btn"]')
        cdp.click('[data-testid="settings-theme-btn"]')
        time.sleep(0.25)
        cdp.snap("10_settings_desktop_light")
        theme_light = cdp.eval_js("document.documentElement.dataset.theme")
        meta_light = cdp.eval_js("document.getElementById('theme-color-meta')?.getAttribute('content')")
        if theme_light != "light" or meta_light != "#f6f6f3":
            raise RuntimeError(f"Theme toggle failed: theme={theme_light} meta={meta_light}")
        cdp.fill('[data-testid="settings-search-input"]', "")
        time.sleep(0.15)
        open_backoffice_tab("bo-tab-advanced")
        # Verify hovered .btn-primary retains visible opaque background (P1-1 regression guard)
        hover_bg = cdp.eval_js("""(() => {
            const btn = document.querySelector('.btn-primary:not([hidden])');
            if (!btn) return null;
            return { normal: getComputedStyle(btn).backgroundColor, btnRect: btn.getBoundingClientRect() };
        })()""")
        if hover_bg and hover_bg.get("btnRect"):
            r = hover_bg["btnRect"]
            cdp.call("Input.dispatchMouseEvent", {"type": "mouseMoved", "x": r["left"] + r["width"] / 2, "y": r["top"] + r["height"] / 2})
            time.sleep(0.08)
            hover_chk = cdp.eval_js("""(() => {
                const btn = document.querySelector('.btn-primary:not([hidden])');
                return btn ? { hovered: btn.matches(':hover'), bg: getComputedStyle(btn).backgroundColor } : null;
            })()""")
            if not hover_chk or not hover_chk.get("hovered") or hover_chk.get("bg") in ("", "rgba(0, 0, 0, 0)", "transparent"):
                raise RuntimeError(f".btn-primary hover check failed: before={hover_bg['normal']} after={hover_chk}")
        # Verify Back Office Tab & Shift+Tab focus trap wraps cleanly inside .bo-sheet (PR 3)
        bo_trap_res = cdp.eval_js("""(() => {
            const sheet = document.querySelector('#backoffice-root .bo-sheet');
            if (!sheet) return { ok: false, reason: 'missing .bo-sheet' };
            const focusables = Array.from(sheet.querySelectorAll('button, [href], input, select, textarea, summary, [tabindex]:not([tabindex="-1"])'))
                .filter(n => !n.disabled && !n.closest('[hidden]') && n.offsetParent !== null);
            if (focusables.length < 2) return { ok: false, reason: 'too few focusables' };
            focusables[0].dataset.boTrapMark = 'first';
            focusables[focusables.length - 1].dataset.boTrapMark = 'last';
            focusables[focusables.length - 1].focus();
            return { ok: true };
        })()""")
        if not bo_trap_res or not bo_trap_res.get("ok"):
            raise RuntimeError(f"Back Office Tab trap setup failed: {bo_trap_res}")
        cdp.call("Input.dispatchKeyEvent", {"type": "keyDown", "key": "Tab", "code": "Tab", "windowsVirtualKeyCode": 9})
        time.sleep(0.05)
        tab_mark = cdp.eval_js("document.activeElement?.dataset?.boTrapMark || null")
        if tab_mark != "first":
            raise RuntimeError(f"Back Office Tab did not wrap to first focusable: {tab_mark!r}")
        cdp.call("Input.dispatchKeyEvent", {"type": "keyDown", "key": "Tab", "code": "Tab", "windowsVirtualKeyCode": 9, "modifiers": 8})
        time.sleep(0.05)
        shift_tab_mark = cdp.eval_js("document.activeElement?.dataset?.boTrapMark || null")
        if shift_tab_mark != "last":
            raise RuntimeError(f"Back Office Shift+Tab did not wrap to last focusable: {shift_tab_mark!r}")
        close_backoffice()
        open_view("catalog")
        cdp.wait_for('[data-testid="catalog-search-input"]')
        time.sleep(0.2)
        if not cdp.eval_js("Boolean(document.querySelector('[data-testid=\"catalog-inspector\"]'))"):
            cdp.click('[data-testid="catalog-inspector-toggle"]')
            cdp.wait_for('[data-testid="catalog-inspector"]')
        if not cdp.eval_js("Boolean(document.querySelector('[data-testid=\"catalog-inspector\"] .star-btn.is-filled'))"):
            cdp.click('[data-testid="inspector-rating-4"]')
            time.sleep(0.15)
        daylight_star_chk = cdp.eval_js("""(() => {
            const st = document.querySelector('[data-testid="catalog-inspector"] .star-btn.is-filled');
            if (!st) return null;
            const parseRgb = (s) => {
                const m = String(s).match(/rgba?\\((\\d+),\\s*(\\d+),\\s*(\\d+)(?:,\\s*([\\d.]+))?\\)/);
                return m ? { r: Number(m[1]), g: Number(m[2]), b: Number(m[3]), a: m[4] === undefined ? 1 : Number(m[4]) } : null;
            };
            const lin = (c) => { const s = c / 255; return s <= 0.03928 ? s / 12.92 : Math.pow((s + 0.055) / 1.055, 2.4); };
            const lum = (rgb) => 0.2126 * lin(rgb.r) + 0.7152 * lin(rgb.g) + 0.0722 * lin(rgb.b);
            const fg = parseRgb(getComputedStyle(st).color);
            let bg = { r: 246, g: 246, b: 243, a: 1 };
            for (let cur = st; cur; cur = cur.parentElement) {
                const p = parseRgb(getComputedStyle(cur).backgroundColor);
                if (p && p.a > 0.9) { bg = p; break; }
            }
            if (!fg) return { c: getComputedStyle(st).color, contrast: 0 };
            const l1 = lum(bg), l2 = lum(fg);
            return { c: getComputedStyle(st).color, bg, contrast: Number(((Math.max(l1, l2) + 0.05) / (Math.min(l1, l2) + 0.05)).toFixed(2)) };
        })()""")
        if not daylight_star_chk or daylight_star_chk.get("contrast", 0) < 3.0 or daylight_star_chk.get("c") == "rgb(180, 83, 9)":
            raise RuntimeError(f"Daylight --star contrast/token invalid: {daylight_star_chk}")
        cdp.snap("10b_catalog_desktop_light")
        open_view("edit")
        cdp.wait_for('[data-testid="edit-tool-adjust"]')
        cdp.click('[data-testid="edit-tool-adjust"]')
        cdp.wait_for('[data-testid="edit-slider-ev_delta"]')
        time.sleep(0.25)
        light_track_contrast = cdp.eval_js("""(() => {
            const t = document.querySelector('.pro-slider-track');
            const loupe = document.querySelector('.edit-workspace > .loupe-shell');
            if (!t || !loupe) return null;
            const bg = getComputedStyle(t).backgroundColor;
            const stageBg = getComputedStyle(loupe).backgroundColor;
            const m = bg.match(/rgba?\\((\\d+),\\s*(\\d+),\\s*(\\d+)/);
            if (!m) return { bg, stageBg, contrast: 0 };
            const lin = (v) => { const s = Number(v) / 255; return s <= 0.03928 ? s / 12.92 : Math.pow((s + 0.055) / 1.055, 2.4); };
            const lTrack = 0.2126 * lin(m[1]) + 0.7152 * lin(m[2]) + 0.0722 * lin(m[3]);
            return { bg, stageBg, contrast: Number(((1.0 + 0.05) / (lTrack + 0.05)).toFixed(2)) };
        })()""")
        if not light_track_contrast or light_track_contrast.get("contrast", 0) < 3.0:
            raise RuntimeError(f"Daylight fader track contrast < 3.0:1: {light_track_contrast}")
        if light_track_contrast.get("stageBg") != "rgb(18, 18, 18)":
            raise RuntimeError(f"Edit stage did not remain matte dark #121212 in Daylight theme: {light_track_contrast}")
        cdp.snap("10c_edit_desktop_light")
        open_backoffice_tab("bo-tab-settings")
        cdp.wait_for('[data-testid="settings-theme-btn"]')
        cdp.click('[data-testid="settings-theme-btn"]')
        open_backoffice_tab("bo-tab-advanced")
        cdp.click('[data-testid="settings-save-btn"]')
        time.sleep(0.3)
        cdp.fill('[data-testid="lib-migrate-target"]', str(tmp_root / "migrated.sqlite"))
        cdp.click('[data-testid="lib-migrate-dry-btn"]')
        time.sleep(0.3)
        close_backoffice()
        print("  ✓ Settings View: theme-color sync, matte #121212 Edit stage in Daylight, config save & Library migrate dry-run verified")

        # 8. Multi-view, multi-viewport layout gate: Desktop (1440x900), Tablet (768x1024), Mobile (390x844)
        def assert_layout_invariants(view_id: str, vp_name: str, vp_w: int, is_mobile: bool):
            err = cdp.eval_js(f"""(() => {{
                const W = window.innerWidth;
                if (document.documentElement.scrollWidth > W) {{
                    return `document scrollWidth=${{document.documentElement.scrollWidth}} > innerWidth=${{W}}`;
                }}
                const badBox = Array.from(document.querySelectorAll('#app-main, #app-main .tonal-panel, #app-main .studio-rail, #app-main .studio-stage, #app-main .table-wrap, #backoffice-root .bo-sheet, #backoffice-root .bo-body, #backoffice-root .tonal-panel, #backoffice-root .table-wrap'))
                    .find(e => e.clientWidth > 0 && e.scrollWidth > e.clientWidth + 1);
                if (badBox) {{
                    const wide = Array.from(badBox.querySelectorAll('*'))
                        .map(el => ({{ el, r: el.getBoundingClientRect() }}))
                        .filter(x => x.r.right > W + 1)
                        .slice(0, 3)
                        .map(x => `${{x.el.tagName}}.${{x.el.className}}(${{x.r.left.toFixed(0)}}..${{x.r.right.toFixed(0)}})`)
                        .join(', ');
                    return `container overflow (${{badBox.className || badBox.id}}): scrollWidth=${{badBox.scrollWidth}} > clientWidth=${{badBox.clientWidth}} [${{wide}}]`;
                }}
                const controls = Array.from(document.querySelectorAll('button, input, select, textarea, [role="tab"]'));
                for (const el of controls) {{
                    if (el.closest('[hidden]') || el.closest('.filmstrip') || el.closest('.param-carousel') || el.closest('.subtab-bar .seg-group')) continue;
                    const cs = getComputedStyle(el);
                    if (cs.display === 'none' || cs.visibility === 'hidden') continue;
                    const r = el.getBoundingClientRect();
                    if (r.width === 0 || r.height === 0) continue;
                    if (r.left < -1 || r.right > W + 1) {{
                        return `control overflow (${{el.dataset?.testid || el.textContent?.trim() || el.tagName}}): left=${{r.left.toFixed(1)}} right=${{r.right.toFixed(1)}} W=${{W}}`;
                    }}
                }}
                const checkRowNoOverlap = (sel) => {{
                    for (const box of document.querySelectorAll(sel)) {{
                        const kids = Array.from(box.querySelectorAll(':scope > button, :scope > .btn, :scope > .seg-btn, :scope > .search-field'))
                            .filter(k => getComputedStyle(k).display !== 'none' && k.getBoundingClientRect().width > 0);
                        for (let i = 1; i < kids.length; i++) {{
                            const a = kids[i - 1].getBoundingClientRect();
                            const b = kids[i].getBoundingClientRect();
                            if (Math.abs(a.top - b.top) < 8 && a.right > b.left + 1.5) {{
                                return `overlapping controls in ${{sel}}: ${{a.right.toFixed(1)}} > ${{b.left.toFixed(1)}}`;
                            }}
                        }}
                    }}
                    return null;
                }};
                const ov = checkRowNoOverlap('.mobile-edit-actions, .act-pair, .ed-actions, .cat-sr, .cat-ma, .seg-group, .loupe-seg, .edit-tool-bar');
                if (ov) return ov;
                for (const tb of document.querySelectorAll('.edit-tool-btn')) {{
                    if (tb.clientWidth > 0 && tb.scrollWidth > tb.clientWidth + 1) {{
                        return `clipped .edit-tool-btn (${{tb.textContent?.trim()}}): scrollWidth=${{tb.scrollWidth}} > clientWidth=${{tb.clientWidth}}`;
                    }}
                }}

                if ({'true' if is_mobile else 'false'}) {{
                    const view = {json.dumps(view_id)};
                    if (view === 'io:locations') {{
                        const itb = document.querySelector('.index-toolbar');
                        const ik = itb ? Array.from(itb.children).map(c => c.getBoundingClientRect()) : [];
                        if (ik.length === 4 && (Math.abs(ik[0].top - ik[1].top) > 6 || Math.abs(ik[2].top - ik[3].top) > 6)) {{
                            return 'mobile .index-toolbar not balanced 2x2 grid';
                        }}
                    }}
                    if (view === 'catalog') {{
                        const sr = document.querySelector('.cat-sr');
                        const inp = sr?.querySelector('.search-field')?.getBoundingClientRect();
                        const fbtn = sr?.querySelector('[data-testid="catalog-filters-btn"]')?.getBoundingClientRect();
                        const ibtn = sr?.querySelector('[data-testid="catalog-info-btn"]')?.getBoundingClientRect();
                        if (!inp || !fbtn || !ibtn || Math.abs(inp.top - fbtn.top) > 10 || Math.abs(inp.top - ibtn.top) > 10) return 'mobile catalog search + Browse/Info not on 1 row';
                        const firstTile = document.querySelector('[data-testid$="-contact-grid"] .tile')?.getBoundingClientRect();
                        const hasPropBar = Boolean(document.querySelector('[data-testid="proposal-diff-bar"], [data-testid="proposal-undo-banner"]'));
                        if (!firstTile || firstTile.top > (hasPropBar ? 240 : 120)) return `mobile catalog first tile too low (top=${{firstTile?.top}} > ${{hasPropBar ? 240 : 120}})`;
                        const tabs = Array.from(document.querySelectorAll('.cat-tr .seg-btn'));
                        if (tabs.length >= 3) {{
                            const y0 = tabs[0].getBoundingClientRect().top;
                            if (tabs.some(t => Math.abs(t.getBoundingClientRect().top - y0) > 6)) return 'mobile catalog view tabs wrapped to second row';
                            const tg = document.querySelector('.cat-tr .seg-group')?.getBoundingClientRect();
                            const tr = document.querySelector('.cat-tr')?.getBoundingClientRect();
                            if (tg && tr && tg.width < tr.width * 0.95) return `mobile catalog tabs not full-width (${{tg.width}} < ${{tr.width}})`;
                        }}
                    }}
                    if (view === 'onboarding' || view === 'settings' || view.startsWith('io:')) {{
                        for (const act of document.querySelectorAll('.ed-actions, .act-pair')) {{
                            const btns = Array.from(act.querySelectorAll(':scope > .btn')).filter(b => b.getBoundingClientRect().width > 0);
                            if (btns.length === 2) {{
                                const r0 = btns[0].getBoundingClientRect();
                                const r1 = btns[1].getBoundingClientRect();
                                const ar = act.getBoundingClientRect();
                                if (Math.abs(r0.top - r1.top) > 6) return `${{view}} 2-button pair wrapped`;
                                if (r0.width + r1.width < ar.width * 0.88) return `${{view}} 2-button pair left half-empty`;
                            }}
                        }}
                    }}
                    if (view === 'edit') {{
                        const lb = document.querySelector('.edit-workspace-mobile .loupe-bottombar .loupe-seg')?.getBoundingClientRect();
                        const lWrap = document.querySelector('.edit-workspace-mobile .loupe-bottombar')?.getBoundingClientRect();
                        if (lb && lWrap && lb.width < lWrap.width * 0.9) return 'mobile edit overlay bar not full-width';
                        const ma = document.querySelector('.mobile-edit-actions')?.getBoundingClientRect();
                        const mBtns = Array.from(document.querySelectorAll('.mobile-edit-actions .btn'));
                        if (!ma || mBtns.length !== 3) return 'missing 3-button .mobile-edit-actions bar';
                        const y0 = mBtns[0].getBoundingClientRect().top;
                        if (mBtns.some(b => Math.abs(b.getBoundingClientRect().top - y0) > 6)) return 'mobile edit bottom action bar wrapped';
                        const fs = document.querySelector('.edit-workspace-mobile > .filmstrip')?.getBoundingClientRect();
                        if (!fs || fs.height > 58) return `mobile edit filmstrip missing or multi-row (h=${{fs?.height}})`;
                    }}
                }}
                return null;
            }})()""")
            if err:
                raise RuntimeError(f"Layout invariant failed ({vp_name} {vp_w}px, view={view_id}): {err}")

        # Desktop 1440x900 all-view sweep + Context Menu checks (PR 3)
        cdp.call("Emulation.setDeviceMetricsOverride", {"width": 1440, "height": 900, "deviceScaleFactor": 1, "mobile": False})
        time.sleep(0.25)
        for view_id in ("onboarding", "io", "catalog", "edit", "people", "settings"):
            open_view(view_id, is_mobile=False)
            time.sleep(0.25)
            assert_layout_invariants(view_id, "desktop", 1440, False)
            if view_id == "io":
                loc_ctx = cdp.eval_js("""(() => {
                    const row = document.querySelector('[data-testid^="location-row-"]');
                    if (!row) return null;
                    const r = row.getBoundingClientRect();
                    row.dispatchEvent(new MouseEvent('contextmenu', { bubbles: true, cancelable: true, clientX: r.left + 20, clientY: r.top + 10 }));
                    const m = document.querySelector('[data-testid="context-menu"]');
                    return m ? m.innerText : null;
                })()""")
                if not loc_ctx or "Scan Location" not in loc_ctx or "Remove Location" not in loc_ctx:
                    raise RuntimeError(f"Location row context menu invalid: {loc_ctx!r}")
                cdp.call("Input.dispatchKeyEvent", {"type": "keyDown", "key": "Escape", "code": "Escape", "windowsVirtualKeyCode": 27})
                time.sleep(0.05)
                if cdp.eval_js("Boolean(document.querySelector('[data-testid=\"context-menu\"]'))"):
                    raise RuntimeError("Location context menu did not close on Escape")
                if not cdp.eval_js("Boolean(document.querySelector('#backoffice-root:not([hidden]) .bo-sheet'))"):
                    raise RuntimeError("Escape on Location context menu should keep #backoffice-root open")
            if view_id == "catalog":
                tile_ctx = cdp.eval_js("""(() => {
                    const tiles = Array.from(document.querySelectorAll('[data-testid$="-contact-grid"] .tile'));
                    if (tiles.length < 2) return null;
                    const t0Id = tiles[0].dataset.testid, t1Id = tiles[1].dataset.testid;
                    tiles[0].click();
                    const t1Live = document.querySelector(`[data-testid="${t1Id}"]`);
                    if (!t1Live) return null;
                    const r = t1Live.getBoundingClientRect();
                    t1Live.dispatchEvent(new MouseEvent('contextmenu', { bubbles: true, cancelable: true, clientX: r.left + 24, clientY: r.top + 24 }));
                    const m = document.querySelector('[data-testid="context-menu"]');
                    return { txt: m ? m.innerText : null, t0: t0Id, t1: t1Id, t1Active: document.querySelector(`[data-testid="${t1Id}"]`)?.classList.contains('active') };
                })()""")
                if not tile_ctx or "Pick" not in str(tile_ctx.get("txt")) or "Reject" not in str(tile_ctx.get("txt")) or "Edit" not in str(tile_ctx.get("txt")) or not tile_ctx.get("t1Active"):
                    raise RuntimeError(f"Photo tile context menu invalid: {tile_ctx!r}")
                # ArrowDown twice inside menu must focus Reject without stepping catalog selection off tile 1
                for _ in range(2):
                    cdp.call("Input.dispatchKeyEvent", {"type": "keyDown", "key": "ArrowDown", "code": "ArrowDown", "windowsVirtualKeyCode": 40})
                time.sleep(0.05)
                menu_nav = cdp.eval_js("""(() => {
                    const activeEl = document.activeElement?.textContent || '';
                    const selTestIds = Array.from(document.querySelectorAll('[data-testid$="-contact-grid"] .tile.active')).map(n => n.dataset.testid);
                    return { activeEl, selTestIds };
                })()""")
                if "Reject" not in str(menu_nav.get("activeEl")) or menu_nav.get("selTestIds") != [tile_ctx["t1"]]:
                    raise RuntimeError(f"Context menu ArrowDown leaked to catalog selection: {menu_nav}")
                cdp.call("Input.dispatchKeyEvent", {"type": "keyDown", "key": "Enter", "code": "Enter", "text": "\r", "unmodifiedText": "\r", "windowsVirtualKeyCode": 13})
                cdp.call("Input.dispatchKeyEvent", {"type": "keyUp", "key": "Enter", "code": "Enter", "windowsVirtualKeyCode": 13})
                time.sleep(0.3)
                after_reject = cdp.eval_js(f"""(() => {{
                    const t0 = document.querySelector('[data-testid="{tile_ctx["t0"]}"]');
                    const t1 = document.querySelector('[data-testid="{tile_ctx["t1"]}"]');
                    return {{ t0Rej: Boolean(t0?.classList.contains('rejected')), t1Rej: Boolean(t1?.classList.contains('rejected')) }};
                }})()""")
                if after_reject.get("t0Rej") or not after_reject.get("t1Rej"):
                    raise RuntimeError(f"Context menu Reject mutated wrong tile (stale closure?): {after_reject}")
                # Restore tile 1 via Unflag in context menu & reselect tile 0
                cdp.eval_js(f"""(() => {{
                    const t1 = document.querySelector('[data-testid="{tile_ctx["t1"]}"]');
                    const r = t1.getBoundingClientRect();
                    t1.dispatchEvent(new MouseEvent('contextmenu', {{ bubbles: true, cancelable: true, clientX: r.left + 24, clientY: r.top + 24 }}));
                    const unflagBtn = Array.from(document.querySelectorAll('[data-testid="context-menu"] .ctx-item')).find(b => b.textContent?.includes('Unflag'));
                    if (unflagBtn) unflagBtn.click();
                }})()""")
                time.sleep(0.3)
                cdp.eval_js(f"document.querySelector('[data-testid=\"{tile_ctx['t0']}\"]')?.click()")
                time.sleep(0.1)
                col_ctx = cdp.eval_js("""(() => {
                    const row = document.querySelector('[data-testid^="collection-row-"]');
                    if (!row) return null;
                    const r = row.getBoundingClientRect();
                    row.dispatchEvent(new MouseEvent('contextmenu', { bubbles: true, cancelable: true, clientX: r.left + 20, clientY: r.top + 10 }));
                    const delBtn = Array.from(document.querySelectorAll('[data-testid="context-menu"] .ctx-item')).find(b => b.textContent?.includes('Delete Collection'));
                    if (!delBtn) return { ok: false, txt: document.querySelector('[data-testid="context-menu"]')?.innerText || '' };
                    delBtn.click();
                    return { ok: true, armedTxt: delBtn.textContent, rowStillPresent: Boolean(document.querySelector(`[data-testid="${row.dataset.testid}"]`)) };
                })()""")
                if not col_ctx or not col_ctx.get("ok") or "Confirm Delete Collection?" not in str(col_ctx.get("armedTxt")) or not col_ctx.get("rowStillPresent"):
                    raise RuntimeError(f"Collection context menu inline confirm failed: {col_ctx}")
                cdp.call("Input.dispatchKeyEvent", {"type": "keyDown", "key": "Escape", "code": "Escape", "windowsVirtualKeyCode": 27})
                time.sleep(0.05)
        close_backoffice()
        print("  ✓ Desktop 1440x900: layout invariants, Tab trap, Daylight --star, and context menus passed across all 6 surfaces")

        # Tablet 768x1024 all-view sweep
        cdp.call("Emulation.setDeviceMetricsOverride", {"width": 768, "height": 1024, "deviceScaleFactor": 1, "mobile": False})
        time.sleep(0.3)
        tablet_hdr_chk = cdp.eval_js("""(() => {
            const st = document.getElementById('header-start')?.getBoundingClientRect();
            const act = document.querySelector('.header-actions')?.getBoundingClientRect();
            if (!st || !act) return 'missing header parts';
            if (Math.abs(st.top - act.top) > 8) return `header actions wrapped to row 2 (st.top=${st.top}, act.top=${act.top})`;
            if (st.right > act.left + 1) return 'tablet header overlap';
            return null;
        })()""")
        if tablet_hdr_chk:
            raise RuntimeError(f"Tablet 768x1024 header check failed: {tablet_hdr_chk}")
        for view_id in ("onboarding", "io", "catalog", "edit", "people", "settings"):
            open_view(view_id, is_mobile=False)
            time.sleep(0.3)
            assert_layout_invariants(view_id, "tablet", 768, False)
            cdp.snap(f"12_tablet_{view_id}")
        close_backoffice()
        print("  ✓ Tablet 768x1024: zero overflow/overlap across all 6 surfaces")

        # Mobile 390x844 layout & touch targets
        cdp.call(
            "Emulation.setDeviceMetricsOverride",
            {"width": 390, "height": 844, "deviceScaleFactor": 2, "mobile": True},
        )
        time.sleep(0.3)
        for view_id in ("onboarding", "io", "catalog", "edit", "people", "settings"):
            open_view(view_id, is_mobile=True)
            time.sleep(0.3)
            if view_id == "io":
                for sub_id in ("locations", "watchers", "ingest", "repos"):
                    open_backoffice_tab(f"io-subtab-{sub_id}", is_mobile=True)
                    assert_layout_invariants(f"io:{sub_id}", "mobile", 390, True)
                    if sub_id == "locations":
                        cdp.snap("11_mobile_io_locations")
                # Escape on Add Location modal must NOT close Back Office sheet underneath (P2-3 regression guard)
                open_backoffice_tab("io-subtab-locations", is_mobile=True)
                cdp.wait_for('[data-testid="loc-open-add-btn"]')
                cdp.click('[data-testid="loc-open-add-btn"]')
                cdp.wait_for('[data-testid="loc-add-modal"]')
                cdp.call("Input.dispatchKeyEvent", {"type": "keyDown", "key": "Escape", "code": "Escape", "windowsVirtualKeyCode": 27})
                time.sleep(0.15)
                if cdp.eval_js("Boolean(document.querySelector('[data-testid=\"loc-add-modal\"]'))"):
                    raise RuntimeError("Escape did not close loc-add-modal")
                if not cdp.eval_js("Boolean(document.querySelector('[data-testid=\"backoffice-sheet\"]'))"):
                    raise RuntimeError("Escape on modal double-closed Back Office sheet underneath")
            cdp.snap(f"11_mobile_{view_id}")
            assert_layout_invariants(view_id, "mobile", 390, True)
            if view_id == "edit":
                cdp.click('[data-testid="loupe-zoom-hud"] [data-zoom="2:1"]')
                time.sleep(0.35)
                mob_zoom_err = cdp.eval_js("""(() => {
                    const st = document.querySelector('.loupe-stage');
                    const top = document.getElementById('app-header');
                    const bot = document.querySelector('.loupe-bottombar');
                    if (!st || !top || !bot) return 'missing loupe chrome';
                    const ov = getComputedStyle(st).overflow;
                    if (ov !== 'hidden') return `mobile zoomed stage overflow=${ov} != hidden`;
                    if (st.clientWidth > window.innerWidth + 1) return `mobile zoomed stage clientWidth=${st.clientWidth} > ${window.innerWidth}`;
                    if (document.documentElement.scrollWidth > window.innerWidth) return `doc overflow ${document.documentElement.scrollWidth}`;
                    const sr = st.getBoundingClientRect();
                    const tr = top.getBoundingClientRect();
                    const br = bot.getBoundingClientRect();
                    if (tr.height < 20 || br.height < 20 || sr.top < tr.bottom - 1 || br.top < sr.bottom - 1) {
                        return `mobile zoomed stage overlapped chrome: top=${tr.bottom} stage=${sr.top}..${sr.bottom} bot=${br.top}`;
                    }
                    return null;
                })()""")
                if mob_zoom_err:
                    raise RuntimeError(f"Mobile Edit 2:1 zoom failed: {mob_zoom_err}")
                cdp.click('[data-testid="loupe-zoom-hud"] [data-zoom="fit"]')
                time.sleep(0.25)
            if view_id == "catalog":
                c_overlap = cdp.eval_js("""(() => {
                    const c = document.querySelector('.catalog-center')?.getBoundingClientRect();
                    const s = document.querySelector('.catalog-sidebar')?.getBoundingClientRect();
                    return (c && s && c.bottom > s.top + 1) ? `center.bottom=${c.bottom} > sidebar.top=${s.top}` : null;
                })()""")
                if c_overlap:
                    raise RuntimeError(f"Mobile catalog vertical overlap at 390x844: {c_overlap}")
                # Sweep mobile Library Cull + Browse sheet (with People) + live Info sheet
                cdp.click('[data-testid="catalog-cull-tab-btn"]')
                cdp.wait_for('[data-testid="cull-pick-btn"]')
                assert_layout_invariants("catalog:cull", "mobile", 390, True)
                cdp.click('[data-testid="catalog-grid-tab-btn"]')
                cdp.wait_for('[data-testid="catalog-filters-btn"]')
                cdp.click('[data-testid="catalog-filters-btn"]')
                cdp.wait_for('[data-testid="catalog-browse-sheet"]')
                cdp.wait_for('[data-testid="people-sidebar-card"]')
                cdp.call("Input.dispatchKeyEvent", {"type": "keyDown", "key": "Escape", "code": "Escape", "windowsVirtualKeyCode": 27})
                time.sleep(0.15)
                cdp.click('[data-testid="catalog-info-btn"]')
                cdp.wait_for('[data-testid="catalog-info-sheet-body"]')
                cdp.click('[data-testid="catalog-info-sheet-body"] [data-testid="inspector-rating-3"]')
                time.sleep(0.3)
                info_live = cdp.eval_js("({ r3: document.querySelector('[data-testid=\"catalog-info-sheet-body\"] [data-testid=\"inspector-rating-3\"]')?.getAttribute('aria-pressed'), r4: document.querySelector('[data-testid=\"catalog-info-sheet-body\"] [data-testid=\"inspector-rating-4\"]')?.getAttribute('aria-pressed') })")
                if info_live != {"r3": "true", "r4": "false"}:
                    raise RuntimeError(f"Mobile Info sheet did not live-refresh rating buttons: {info_live!r}")
                cdp.click('[data-testid="catalog-info-sheet-body"] [data-testid="inspector-rating-5"]')
                time.sleep(0.3)
                cdp.call("Input.dispatchKeyEvent", {"type": "keyDown", "key": "Escape", "code": "Escape", "windowsVirtualKeyCode": 27})
                time.sleep(0.15)
            if view_id == "people":
                p_clip = cdp.eval_js("""(() => {
                    const top = document.querySelector('.loupe-topbar')?.getBoundingClientRect();
                    const st = document.querySelector('.loupe-stage')?.getBoundingClientRect();
                    const btn = document.querySelector('[data-testid="people-add-face-toggle"]')?.getBoundingClientRect();
                    if (!top || !st || !btn) return 'missing people loupe chrome';
                    if (btn.bottom > top.bottom + 1 || top.bottom > st.top + 1) {
                        return `people topbar clipped: btn.bottom=${btn.bottom} top.bottom=${top.bottom} stage.top=${st.top}`;
                    }
                    return null;
                })()""")
                if p_clip:
                    raise RuntimeError(f"Mobile People topbar overlap at 390x844: {p_clip}")
                cdp.click('[data-testid="people-directory-btn"]')
                cdp.wait_for('[data-testid="people-directory-sheet"]')
                cdp.wait_for('[data-testid="people-sheet-body"]')
                cdp.call("Input.dispatchKeyEvent", {"type": "keyDown", "key": "Escape", "code": "Escape", "windowsVirtualKeyCode": 27})
                time.sleep(0.15)
            if view_id == "edit":
                v_overlap = cdp.eval_js("""(() => {
                    const l = document.querySelector('.edit-workspace > .loupe-shell')?.getBoundingClientRect();
                    const t = document.querySelector('.mobile-edit-tabs')?.getBoundingClientRect();
                    const p = document.querySelector('.param-carousel');
                    const ap = document.querySelector('[data-testid="edit-apply-batch-btn"]')?.getBoundingClientRect();
                    const hdrSt = document.getElementById('header-start')?.getBoundingClientRect();
                    const hdrAct = document.querySelector('.header-actions')?.getBoundingClientRect();
                    if (l && t && l.bottom > t.top + 1) return `loupe.bottom=${l.bottom} > tabs.top=${t.top}`;
                    if (l && l.height < 300) return `loupe.height=${l.height} < 300 (photo stage must dominate mobile Edit)`;
                    if (t && t.height < 28) return `tabs.height=${t.height} < 28`;
                    if (ap && ap.bottom > window.innerHeight + 1) return `Apply button clipped at bottom (${ap.bottom} > ${window.innerHeight})`;
                    if (hdrSt && hdrAct && hdrSt.right > hdrAct.left + 1) return `mobile detail header overlap (${hdrSt.right} > ${hdrAct.left})`;
                    if (!p) return 'missing .param-carousel on mobile Edit';
                    return null;
                })()""")
                if v_overlap:
                    raise RuntimeError(f"Mobile edit vertical overlap at 390x844: {v_overlap}")
                cdp.click('[data-testid="edit-mobile-tab-wheel"]')
                cdp.wait_for('[data-testid="edit-color-wheel"]')
                cdp.snap("11b_mobile_edit_wheel")
                cdp.click('[data-testid="edit-mobile-tools-btn"]')
                cdp.wait_for('[data-testid="edit-tool-history"]')
                cdp.click('[data-testid="edit-tool-history"]')
                time.sleep(0.15)
                hist_row_err = cdp.eval_js("""(() => {
                    const row = document.querySelector('.history-row');
                    if (!row) return null;
                    const rr = row.getBoundingClientRect();
                    const btn = row.querySelector('.btn')?.getBoundingClientRect();
                    if (btn && btn.width > rr.width * 0.5) return `history-row button stretched (${btn.width} > 50% of ${rr.width})`;
                    return null;
                })()""")
                if hist_row_err:
                    raise RuntimeError(hist_row_err)
                cdp.click('[data-testid="edit-mobile-tab-adjust"]')
        close_backoffice()
        open_view("catalog", is_mobile=True)
        if cdp.eval_js("Boolean(document.getElementById('mobile-nav'))"):
            raise RuntimeError("#mobile-nav should not be rendered")
        hdr_overlap = cdp.eval_js("""(() => {
            const st = document.getElementById('header-start')?.getBoundingClientRect();
            const act = document.querySelector('.header-actions')?.getBoundingClientRect();
            if (!st || !act) return null;
            if (st.right > act.left + 1) return `header-start.right=${st.right} > actions.left=${act.left}`;
            return null;
        })()""")
        if hdr_overlap:
            raise RuntimeError(f"Mobile header overlap at 390x844: {hdr_overlap}")
        print("  ✓ Mobile 390x844: zero bottom bar, zero horizontal overflow, zero half-empty rows across all views")

        # 8b. Lazy-loaded Proposal Diff Bar + Host RPC + Diff Modal + 1-click Undo (Mobile + Desktop Dark + Desktop Light)
        if cdp.eval_js("performance.getEntriesByType('resource').some(r => r.name.includes('proposals.js'))"):
            raise RuntimeError("proposals.js was loaded before any proposal was staged!")
        rpc_probe = cdp.eval_js("""(async () => {
            const rpc = async (method, params) => {
                const res = await fetch('/api/rpc', {
                    method: 'POST',
                    headers: { 'Content-Type': 'application/json' },
                    body: JSON.stringify({ jsonrpc: '2.0', id: 1, method, params }),
                });
                return res.json();
            };
            const conn = await rpc('mud.connect', {});
            const q = await rpc('mud.query', { query: '*', options: { limit: 10 } });
            const assets = Array.isArray(q?.result) ? q.result : [];
            if (assets.length < 2) return { err: 'need >= 2 assets', q };
            const online = assets.filter(a => a.filename && a.filename.startsWith('IMG_') && a.flag === 'none');
            const a0 = online[0] || assets[0];
            const a1 = online[1] || assets[1];
            const aid0 = a0.id;
            const aid1 = a1.id;
            const proxy = await rpc('img.render_proxy', { asset_id: aid0, options: { max_edge: 128 } });
            const cull = await rpc('img.cull_telemetry_batch', { asset_ids: [aid0] });
            const st = await rpc('proposals.stage', {
                input: {
                    title: 'E2E Proposal 1',
                    ops: [
                        { asset_id: aid0, op_kind: 'set_flag', value: 'pick' },
                        { asset_id: aid1, op_kind: 'set_rating', value: 4 }
                    ]
                }
            });
            return { conn, proxy, cull, st, aid0, aid1, prev0Flag: a0.flag, prev1Rating: a1.rating };
        })()""")
        if rpc_probe.get("err") or not rpc_probe.get("conn", {}).get("result", {}).get("protocol_version"):
            raise RuntimeError(f"POST /api/rpc mud.connect/mud.query failed: {rpc_probe}")
        if not isinstance(rpc_probe.get("proxy", {}).get("result"), str) or rpc_probe["aid0"] not in (rpc_probe.get("cull", {}).get("result") or {}):
            raise RuntimeError(f"POST /api/rpc img.render_proxy/cull_telemetry_batch failed: {rpc_probe}")
        prop_id = rpc_probe.get("st", {}).get("result", {}).get("proposal_id")
        if not prop_id:
            raise RuntimeError(f"POST /api/rpc proposals.stage failed: {rpc_probe}")

        cdp.wait_for('[data-testid="proposal-diff-bar"]', timeout=8.0)
        bar_txt = cdp.eval_js("document.querySelector('[data-testid=\"proposal-diff-summary\"]')?.textContent || ''")
        if "E2E Proposal 1" not in bar_txt or "+1 picks" not in bar_txt or "1 ratings" not in bar_txt:
            raise RuntimeError(f"Proposal diff summary mismatch: {bar_txt!r}")
        assert_layout_invariants("catalog", "mobile", 390, True)
        cdp.snap("13_mobile_proposal_bar")

        cdp.call("Emulation.setDeviceMetricsOverride", {"width": 1440, "height": 900, "deviceScaleFactor": 1, "mobile": False})
        time.sleep(0.25)
        assert_layout_invariants("catalog", "desktop", 1440, False)
        cdp.snap("13_desktop_dark_proposal_bar")
        # Toggle Daylight theme briefly to verify Proposal Diff Bar contrast in light theme
        cdp.eval_js("document.documentElement.dataset.theme = 'light'")
        time.sleep(0.15)
        cdp.snap("13_desktop_light_proposal_bar")
        cdp.eval_js("document.documentElement.dataset.theme = 'dark'")
        time.sleep(0.1)

        cdp.click('[data-testid="proposal-review-diff-btn"]')
        cdp.wait_for('[data-testid="proposal-diff-modal"]')
        cdp.click('[data-testid="proposal-modal-accept-btn"]')
        cdp.wait_for('[data-testid="proposal-undo-banner"]', timeout=8.0)
        # Verify catalog picks/ratings updated after Accept
        after_accept = cdp.eval_js("""(async () => {
            const r = await fetch('/api/rpc', {
                method: 'POST',
                headers: { 'Content-Type': 'application/json' },
                body: JSON.stringify({ jsonrpc: '2.0', id: 2, method: 'mud.query', params: { query: '*', options: { limit: 20 } } }),
            });
            return r.json();
        })()""")
        acc_map = {a["id"]: a for a in (after_accept.get("result") or [])}
        if acc_map.get(rpc_probe["aid0"], {}).get("flag") != "pick" or acc_map.get(rpc_probe["aid1"], {}).get("rating") != 4:
            raise RuntimeError(f"Accept did not update aid0 flag='pick' / aid1 rating=4: {acc_map}")
        # Verify 1-click Undo reverts the batch, restores prior values, and syncs ProposalStatus::Reverted
        cdp.click('[data-testid="proposal-undo-btn"]')
        deadline = time.time() + 8.0
        while time.time() < deadline:
            if not cdp.eval_js("Boolean(document.querySelector('[data-testid=\"proposal-undo-banner\"]'))"):
                break
            time.sleep(0.1)
        after_undo = cdp.eval_js("""(async () => {
            const r = await fetch('/api/rpc', {
                method: 'POST',
                headers: { 'Content-Type': 'application/json' },
                body: JSON.stringify({ jsonrpc: '2.0', id: 3, method: 'mud.query', params: { query: '*', options: { limit: 20 } } }),
            });
            return r.json();
        })()""")
        undo_map = {a["id"]: a for a in (after_undo.get("result") or [])}
        if undo_map.get(rpc_probe["aid0"], {}).get("flag") != rpc_probe["prev0Flag"] or undo_map.get(rpc_probe["aid1"], {}).get("rating") != rpc_probe["prev1Rating"]:
            raise RuntimeError(f"1-click Undo did not restore prior flag/rating: {undo_map}")
        rev_chk = cdp.eval_js("""(async () => {
            const r = await fetch('/api/proposals?status=reverted');
            return r.json();
        })()""")
        if not any(p.get("proposal_id") == prop_id for p in rev_chk.get("proposals", [])):
            raise RuntimeError(f"1-click Undo did not sync reverted status: {rev_chk}")

        # Stage a second proposal and Discard it via banner button
        prop2_id = cdp.eval_js(f"""(async () => {{
            const res = await fetch('/api/proposals', {{
                method: 'POST',
                headers: {{ 'Content-Type': 'application/json' }},
                body: JSON.stringify({{
                    title: 'E2E Proposal Discard',
                    ops: [{{ asset_id: '{rpc_probe["aid0"]}', op_kind: 'set_flag', value: 'reject' }}]
                }})
            }});
            const j = await res.json();
            return j.summary?.proposal_id || j.proposal_id;
        }})()""")
        cdp.wait_for('[data-testid="proposal-diff-bar"]', timeout=8.0)
        cdp.click('[data-testid="proposal-discard-btn"]')
        deadline = time.time() + 8.0
        while time.time() < deadline:
            if not cdp.eval_js("Boolean(document.querySelector('[data-testid=\"proposal-diff-bar\"]'))"):
                break
            time.sleep(0.1)
        disc_chk = cdp.eval_js("""(async () => {
            const r = await fetch('/api/proposals?status=discarded');
            return r.json();
        })()""")
        if not any(p.get("proposal_id") == prop2_id for p in disc_chk.get("proposals", [])):
            raise RuntimeError(f"Discard button did not mark proposal discarded: {disc_chk}")
        print("  ✓ Lazy-loaded Proposal Diff Bar, Host RPC, Diff Modal, 1-click Undo, and Discard verified")

        # 8c. Lazy ⌘K Command Sheet, ~1.5KB textContent View Code, & Playable Burst Cull -> Accept -> 1-click Undo
        if cdp.eval_js("performance.getEntriesByType('resource').some(r => r.name.includes('views/ai.js'))"):
            raise RuntimeError("ai.js was loaded before Mod+K or AI click!")

        pre_cull_assets = cdp.eval_js("""(async () => {
            const r = await fetch('/api/rpc', {
                method: 'POST',
                headers: { 'Content-Type': 'application/json' },
                body: JSON.stringify({ jsonrpc: '2.0', id: 10, method: 'mud.query', params: { query: '*', options: { limit: 50 } } }),
            });
            return r.json();
        })()""")
        pre_cull_flags = {a["id"]: a.get("flag") for a in (pre_cull_assets.get("result") or [])}

        # Open ⌘K via keyboard shortcut (Ctrl+K)
        cdp.eval_js("window.dispatchEvent(new KeyboardEvent('keydown', { key: 'k', ctrlKey: true, bubbles: true }))")
        cdp.wait_for('[data-testid="agent-sheet"]', timeout=8.0)
        cdp.wait_for('[data-testid="agent-wf-burst-cull"]')
        cdp.wait_for('[data-testid="agent-wf-target-look"]')

        # Open View Code drawer and verify textContent-only highlighted spans (0 innerHTML)
        cdp.click('[data-testid="agent-view-code-btn"]')
        cdp.wait_for('[data-testid="agent-code-drawer"]')
        span_count = cdp.eval_js("document.querySelectorAll('[data-testid=\"agent-code-highlight\"] span.tok-kw, [data-testid=\"agent-code-highlight\"] span.tok-sdk').length")
        if not span_count or span_count < 5:
            raise RuntimeError(f"View Code did not render syntax-highlighted spans: {span_count}")
        cdp.snap("14_desktop_dark_agent_view_code")
        cdp.eval_js("document.documentElement.dataset.theme = 'light'")
        time.sleep(0.15)
        cdp.snap("14_desktop_light_agent_view_code")
        cdp.eval_js("document.documentElement.dataset.theme = 'dark'")
        time.sleep(0.1)

        # Run Burst Cull live inside the app
        cdp.click('[data-testid="agent-run-btn"]')
        deadline = time.time() + 15.0
        while time.time() < deadline:
            if cdp.eval_js("Boolean(document.querySelector('[data-testid=\"proposal-diff-bar\"]'))"):
                break
            if cdp.eval_js("Boolean(document.querySelector('[data-testid=\"agent-oracle-card\"]'))"):
                has_choice = cdp.eval_js("Boolean(document.querySelector('[data-testid^=\"agent-oracle-choice-\"]'))")
                if has_choice:
                    cdp.click('[data-testid^="agent-oracle-choice-"]')
                else:
                    cdp.click('[data-testid="agent-oracle-abstain-btn"]')
            time.sleep(0.15)
        cdp.wait_for('[data-testid="proposal-diff-bar"]', timeout=5.0)
        burst_summary = cdp.eval_js("document.querySelector('[data-testid=\"proposal-diff-summary\"]')?.textContent || ''")
        if "Burst cull" not in burst_summary:
            raise RuntimeError(f"Expected Burst cull proposal summary, got: {burst_summary!r}")
        cdp.snap("14_desktop_dark_burst_cull_proposal_bar")

        # Click [View Code] directly from the Proposal Diff Bar
        cdp.click('[data-testid="proposal-view-code-btn"]')
        cdp.wait_for('[data-testid="agent-code-drawer"]', timeout=8.0)
        cdp.eval_js("document.querySelector('[data-testid=\"agent-command-sheet\"] button[aria-label=\"Close modal\"]')?.click()")
        time.sleep(0.15)

        # Accept Burst Cull proposal -> verify catalog flags update -> 1-click Undo -> verify revert
        cdp.click('[data-testid="proposal-accept-btn"]')
        cdp.wait_for('[data-testid="proposal-undo-banner"]', timeout=8.0)
        post_cull_assets = cdp.eval_js("""(async () => {
            const r = await fetch('/api/rpc', {
                method: 'POST',
                headers: { 'Content-Type': 'application/json' },
                body: JSON.stringify({ jsonrpc: '2.0', id: 11, method: 'mud.query', params: { query: '*', options: { limit: 50 } } }),
            });
            return r.json();
        })()""")
        post_cull_flags = {a["id"]: a.get("flag") for a in (post_cull_assets.get("result") or [])}
        if post_cull_flags == pre_cull_flags or not any(post_cull_flags.get(aid) in ("pick", "reject") for aid in post_cull_flags):
            raise RuntimeError(f"Burst Cull Accept did not update asset flags: pre={pre_cull_flags}, post={post_cull_flags}")

        cdp.click('[data-testid="proposal-undo-btn"]')
        deadline = time.time() + 8.0
        while time.time() < deadline:
            if not cdp.eval_js("Boolean(document.querySelector('[data-testid=\"proposal-undo-banner\"]'))"):
                break
            time.sleep(0.1)
        reverted_assets = cdp.eval_js("""(async () => {
            const r = await fetch('/api/rpc', {
                method: 'POST',
                headers: { 'Content-Type': 'application/json' },
                body: JSON.stringify({ jsonrpc: '2.0', id: 12, method: 'mud.query', params: { query: '*', options: { limit: 50 } } }),
            });
            return r.json();
        })()""")
        reverted_flags = {a["id"]: a.get("flag") for a in (reverted_assets.get("result") or [])}
        if reverted_flags != pre_cull_flags:
            raise RuntimeError(f"1-click Undo after Burst Cull did not restore flags: got {reverted_flags}, expected {pre_cull_flags}")

        # Verify Mobile 390x844 ⌘K Command Sheet layout & zero horizontal overflow
        cdp.call("Emulation.setDeviceMetricsOverride", {"width": 390, "height": 844, "deviceScaleFactor": 2, "mobile": True})
        time.sleep(0.2)
        cdp.click('[data-testid="catalog-agent-btn"]')
        cdp.wait_for('[data-testid="agent-sheet"]', timeout=8.0)
        assert_layout_invariants("catalog", "mobile", 390, True)
        cdp.snap("14_mobile_agent_sheet")
        cdp.eval_js("document.querySelector('[data-testid=\"agent-command-sheet\"] button[aria-label=\"Close modal\"]')?.click()")
        cdp.call("Emulation.setDeviceMetricsOverride", {"width": 1440, "height": 900, "deviceScaleFactor": 1, "mobile": False})
        time.sleep(0.15)
        print("  ✓ Lazy ⌘K Command Sheet, View Code (textContent), Burst Cull -> Accept -> 1-click Undo verified")

        # 9. Check zero console/runtime/network errors & collect V8 JS + CSS coverage
        cdp.drain()
        js_scripts = {}
        css_sheets = {}
        for ev in cdp.events:
            m = ev.get("method", "")
            p = ev.get("params", {})
            if m == "CSS.styleSheetAdded":
                hdr = p.get("header", {})
                if hdr.get("sourceURL", "").startswith(base_url):
                    css_sheets[hdr["styleSheetId"]] = hdr.get("length", 0)
        bad_errors = cdp.console_errors + cdp.network_failures
        if bad_errors:
            raise RuntimeError("Browser/network errors detected:\n  " + "\n  ".join(bad_errors))

        js_cov = pre_reload_js_cov + cdp.call("Profiler.takePreciseCoverage").get("result", [])
        css_cov = pre_reload_css_cov + cdp.call("CSS.stopRuleUsageTracking").get("ruleUsage", [])
        cov = compute_v8_coverage(js_scripts, js_cov, css_sheets, css_cov)
        print(f"  ✓ V8 Coverage: JS {cov['js']['pct']}% ({cov['js']['covered_bytes']}/{cov['js']['total_bytes']} B), CSS {cov['css']['pct']}%")

        report = {
            "schema": "mudroom.ui_e2e_report@v1",
            "initial_payload_kb": round(init_kb, 2),
            "mobile_cold_setup_kb": round(mobile_cold_kb, 2),
            "returning_library_kb": round(returning_lib_kb, 2),
            "tauri_only_shell": True,
            "mobile_overflow": False,
            "errors": 0,
            "coverage": cov,
        }
        print("  E2E JSON:", json.dumps(report))
        if JSON_OUT:
            pathlib.Path(JSON_OUT).parent.mkdir(parents=True, exist_ok=True)
            pathlib.Path(JSON_OUT).write_text(json.dumps(report, indent=2) + "\n", encoding="utf-8")

        summary_path = os.environ.get("GITHUB_STEP_SUMMARY")
        if summary_path:
            with open(summary_path, "a", encoding="utf-8") as fh:
                fh.write("\n### Mudroom Web UI E2E & V8 Coverage\n\n")
                fh.write("| Metric | Value |\n|---|---|\n")
                fh.write(f"| Initial Web Payload | `{report['initial_payload_kb']} KB` (<= 90 KB) |\n")
                fh.write(f"| Tauri-only Shell | `PASS` (0 SW/PWA/auth) |\n")
                fh.write(f"| JS Coverage (V8 Precise) | `{cov['js']['pct']}%` ({cov['js']['covered_bytes']}/{cov['js']['total_bytes']} B) |\n")
                fh.write(f"| CSS Rule Coverage | `{cov['css']['pct']}%` ({cov['css']['covered_bytes']}/{cov['css']['total_bytes']} B) |\n")

    finally:
        if chrome_proc is not None:
            chrome_proc.terminate()
            try:
                chrome_proc.wait(timeout=5)
            except subprocess.TimeoutExpired:
                chrome_proc.kill()
        if server_proc is not None:
            server_proc.terminate()
            try:
                server_proc.wait(timeout=5)
            except subprocess.TimeoutExpired:
                server_proc.kill()
        shutil.rmtree(tmp_root, ignore_errors=True)


if __name__ == "__main__":
    main()
PY
echo "✓ All Web UI Chrome CDP E2E checks passed"
