#!/usr/bin/env bash
# Stage 0: Portable Mudroom architecture, feature-map, boundary, and hygiene check
set -euo pipefail
export PYTHONDONTWRITEBYTECODE=1

VERBOSE=0
CHANGED_ONLY=0
SKIP_CARGO=0
EXPLICIT_FILES_SET=0
EXPLICIT_FILES=()
ROOT=""

usage() {
  cat <<'EOF'
Usage: verifiers/doctor.sh [--root <DIR>] [--verbose|-v] [--strict] [--changed-only|--diff] [--files <LIST>] [--skip-cargo] [-h|--help]

Stage 0 portable health, feature-map parity, boundary, and structural hygiene checks.
  --strict               Accepted for explicit CI invocation (Stage 0 always fails on findings).
  --changed-only, --diff Fast inner-loop mode scoped to modified files (via --files,
                         MUDROOM_CHANGED_FILES, or git). Falls back to full strict checks when VCS
                         metadata is unavailable or when verifiers/, specs/, .github/, or root
                         Cargo.toml/Cargo.lock are touched.
  --files <LIST>         Explicit comma/semicolon/newline-separated changed paths (repeatable;
                         implies --changed-only).
  --skip-cargo           Skip the `cargo check -p mudroom-core --target wasm32-unknown-unknown` step.
EOF
}

while [[ $# -gt 0 ]]; do
  case "$1" in
    --root)
      if [[ $# -lt 2 ]]; then
        echo "  ✗ --root requires a directory argument" >&2
        exit 2
      fi
      ROOT="$2"
      shift 2
      ;;
    --verbose|-v)
      VERBOSE=1
      shift
      ;;
    --strict)
      shift
      ;;
    --changed-only|--diff)
      CHANGED_ONLY=1
      shift
      ;;
    --files)
      if [[ $# -lt 2 ]]; then
        echo "  ✗ --files requires a path or comma-separated list" >&2
        exit 2
      fi
      EXPLICIT_FILES_SET=1
      EXPLICIT_FILES+=("$2")
      CHANGED_ONLY=1
      shift 2
      ;;
    --skip-cargo)
      SKIP_CARGO=1
      shift
      ;;
    -h|--help)
      usage
      exit 0
      ;;
    *)
      echo "  ✗ Unknown option: $1" >&2
      usage >&2
      exit 2
      ;;
  esac
done

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
if [[ -z "${ROOT}" ]]; then
  ROOT="$(cd "${SCRIPT_DIR}/.." && pwd)"
else
  ROOT="$(cd "${ROOT}" && pwd)"
fi

PYTHON_BIN="${PYTHON3_BIN:-python3}"

_norm_paths() {
  local raw=""
  while IFS= read -r raw || [[ -n "${raw}" ]]; do
    raw="${raw%$'\r'}"
    raw="${raw#"${raw%%[![:space:]]*}"}"
    raw="${raw%"${raw##*[![:space:]]}"}"
    [[ -z "${raw}" ]] && continue
    if [[ "${raw}" == "${ROOT}/"* ]]; then
      raw="${raw#"${ROOT}/"}"
    fi
    while [[ "${raw}" == ./* ]]; do
      raw="${raw#./}"
    done
    [[ -z "${raw}" ]] && continue
    printf '%s\n' "${raw}"
  done | LC_ALL=C sort -u
}

_detect_changed_files() {
  if [[ "${EXPLICIT_FILES_SET}" == "1" ]]; then
    local joined="" item="" out=""
    for item in ${EXPLICIT_FILES[@]+"${EXPLICIT_FILES[@]}"}; do
      joined+="${item}"$'\n'
    done
    out="$(printf '%s' "${joined}" | tr ',;' '\n\n' | _norm_paths)"
    [[ -n "${out}" ]] || return 1
    printf '%s\n' "${out}"
    return 0
  fi
  if [[ -n "${MUDROOM_CHANGED_FILES:-}" ]]; then
    local out=""
    out="$(printf '%s\n' "${MUDROOM_CHANGED_FILES}" | tr ',;' '\n\n' | _norm_paths)"
    [[ -n "${out}" ]] || return 1
    printf '%s\n' "${out}"
    return 0
  fi
  if [[ -e "${ROOT}/.git" ]] && command -v git >/dev/null 2>&1; then
    local diff_out="" cached_out="" untracked_out=""
    if git -C "${ROOT}" rev-parse --verify HEAD >/dev/null 2>&1; then
      diff_out="$(git -C "${ROOT}" diff --no-renames --name-only HEAD 2>/dev/null)" || return 1
    fi
    cached_out="$(git -C "${ROOT}" diff --no-renames --cached --name-only 2>/dev/null)" || return 1
    untracked_out="$(git -C "${ROOT}" ls-files --others --exclude-standard 2>/dev/null)" || return 1
    printf '%s\n%s\n%s\n' "${diff_out}" "${cached_out}" "${untracked_out}" | _norm_paths
    return 0
  fi
  return 1
}

DOCTOR_DIFF_SCOPED=0
DOCTOR_CHANGED_FILES=""
DOCTOR_RUN_WASM=1
DOCTOR_SCOPE_NOTE=""

if [[ "${CHANGED_ONLY}" == "1" ]]; then
  if DOCTOR_CHANGED_FILES="$(_detect_changed_files)"; then
    if [[ -z "${DOCTOR_CHANGED_FILES}" ]]; then
      DOCTOR_DIFF_SCOPED=1
      DOCTOR_RUN_WASM=0
      DOCTOR_SCOPE_NOTE="  [doctor] --changed-only: 0 pending changed files; running fast structural checks"
    else
      fallback_reason=""
      has_core_rs=0
      while IFS= read -r _cf; do
        [[ -z "${_cf}" ]] && continue
        case "${_cf}" in
          verifiers/*|specs/*|.github/*|Cargo.toml|Cargo.lock)
            fallback_reason="shared guardrail/manifest change (${_cf})"
            break
            ;;
          crates/mudroom-core/*.rs|crates/mudroom-core/*/*.rs|crates/mudroom-core/Cargo.toml)
            has_core_rs=1
            ;;
        esac
      done <<< "${DOCTOR_CHANGED_FILES}"
      if [[ -n "${fallback_reason}" ]]; then
        DOCTOR_DIFF_SCOPED=0
        DOCTOR_SCOPE_NOTE="  [doctor] --changed-only: full strict fallback (${fallback_reason})"
      else
        DOCTOR_DIFF_SCOPED=1
        DOCTOR_RUN_WASM="${has_core_rs}"
        DOCTOR_SCOPE_NOTE="  [doctor] --changed-only: scoped to $(printf '%s\n' "${DOCTOR_CHANGED_FILES}" | wc -l | tr -d ' ') file(s) (wasm32=${DOCTOR_RUN_WASM})"
      fi
    fi
  else
    DOCTOR_DIFF_SCOPED=0
    DOCTOR_SCOPE_NOTE="  [doctor] --changed-only: no VCS metadata; falling back to full strict"
  fi
fi

echo "=== [doctor] Checking Mudroom environment, feature map, & architectural invariants ==="
[[ -n "${DOCTOR_SCOPE_NOTE}" ]] && echo "${DOCTOR_SCOPE_NOTE}"

for bin in "${PYTHON_BIN}"; do
  if ! command -v "${bin}" >/dev/null 2>&1; then
    echo "  ✗ Missing required binary in PATH: ${bin}" >&2
    exit 1
  fi
done
if [[ "${SKIP_CARGO}" != "1" ]] && ! command -v cargo >/dev/null 2>&1; then
  echo "  ✗ Missing required binary in PATH: cargo" >&2
  exit 1
fi
echo "  ✓ Required tooling available"

for req in README.md doctor.sh compile.sh test.sh; do
  if [[ ! -s "${SCRIPT_DIR}/${req}" ]]; then
    echo "  ✗ Missing or empty verifier file: ${SCRIPT_DIR}/${req}" >&2
    exit 1
  fi
done
echo "  ✓ Verifier ladder scripts present under ${SCRIPT_DIR}"

if [[ ! -f "${ROOT}/Cargo.toml" ]]; then
  echo "  ✗ Workspace Cargo.toml not found at ${ROOT}" >&2
  exit 1
fi
echo "  ✓ Workspace root verified: ${ROOT}"

DOCTOR_CHANGED_FILES="${DOCTOR_CHANGED_FILES}" \
DOCTOR_DIFF_SCOPED="${DOCTOR_DIFF_SCOPED}" \
VERBOSE="${VERBOSE}" \
"${PYTHON_BIN}" - "${ROOT}" <<'PY'
import datetime
import os
import pathlib
import re
import sys

try:
    import tomllib
except ImportError:
    tomllib = None

root = pathlib.Path(sys.argv[1]).resolve()
verbose = os.environ.get("VERBOSE", "0") == "1"
diff_scoped = os.environ.get("DOCTOR_DIFF_SCOPED", "0") == "1"
diff_files = {
    line.strip().removeprefix("./")
    for line in os.environ.get("DOCTOR_CHANGED_FILES", "").splitlines()
    if line.strip()
}

findings: list[tuple[str, str, str]] = []


def add_finding(category: str, location: str, detail: str) -> None:
    findings.append((category, location, detail))


def scan_rust(src: str, *, keep_strings: bool = False) -> tuple[str, list[tuple[int, str]]]:
    """Tokenizes Rust source into (code_with_comments_and_literals_masked, nondoc_line_comments)."""
    out: list[str] = []
    nondoc_comments: list[tuple[int, str]] = []
    n = len(src)
    i = 0
    lineno = 1

    while i < n:
        ch = src[i]
        nxt = src[i + 1] if i + 1 < n else ""

        if ch == "\n":
            out.append("\n")
            lineno += 1
            i += 1
            continue

        # Line comment
        if ch == "/" and nxt == "/":
            start = i
            while i < n and src[i] != "\n":
                out.append(" ")
                i += 1
            comment = src[start:i]
            if not (
                comment.startswith("//!")
                or (comment.startswith("///") and not comment.startswith("////"))
            ):
                nondoc_comments.append((lineno, comment[2:]))
            continue

        # Block comment (supports nesting)
        if ch == "/" and nxt == "*":
            depth = 1
            out.extend((" ", " "))
            i += 2
            while i < n and depth > 0:
                c = src[i]
                c2 = src[i + 1] if i + 1 < n else ""
                if c == "/" and c2 == "*":
                    depth += 1
                    out.extend((" ", " "))
                    i += 2
                elif c == "*" and c2 == "/":
                    depth -= 1
                    out.extend((" ", " "))
                    i += 2
                elif c == "\n":
                    out.append("\n")
                    lineno += 1
                    i += 1
                else:
                    out.append(" ")
                    i += 1
            continue

        # Raw string literal: r"..." / r#"..."# / br"..." / br#"..."#
        raw_prefix = None
        if ch == "r" and (i == 0 or not (src[i - 1].isalnum() or src[i - 1] == "_")):
            raw_prefix = i + 1
        elif (
            ch == "b"
            and nxt == "r"
            and (i == 0 or not (src[i - 1].isalnum() or src[i - 1] == "_"))
        ):
            raw_prefix = i + 2
        if raw_prefix is not None:
            j = raw_prefix
            hashes = 0
            while j < n and src[j] == "#":
                hashes += 1
                j += 1
            if j < n and src[j] == '"':
                start = i
                j += 1
                while j < n:
                    if src[j] == "\n":
                        lineno += 1
                    elif src[j] == '"':
                        end_h = j + 1
                        k = 0
                        while k < hashes and end_h + k < n and src[end_h + k] == "#":
                            k += 1
                        if k == hashes:
                            j = end_h + k
                            break
                    j += 1
                seg = src[start:j]
                if keep_strings:
                    out.append(seg)
                else:
                    out.extend("\n" if c == "\n" else " " for c in seg)
                i = j
                continue

        # Normal or byte string literal: "..." or b"..."
        str_start = None
        if ch == '"':
            str_start = i
            j = i + 1
        elif ch == "b" and nxt == '"' and (i == 0 or not (src[i - 1].isalnum() or src[i - 1] == "_")):
            str_start = i
            j = i + 2
        else:
            j = -1
        if str_start is not None:
            while j < n:
                if src[j] == "\\":
                    if j + 1 < n and src[j + 1] == "\n":
                        lineno += 1
                    j += 2
                    continue
                if src[j] == "\n":
                    lineno += 1
                if src[j] == '"':
                    j += 1
                    break
                j += 1
            seg = src[str_start:j]
            if keep_strings:
                out.append(seg)
            else:
                out.extend("\n" if c == "\n" else " " for c in seg)
            i = j
            continue

        # Char or byte-char literal ('x', '\'', '\u{...}', b'x') vs lifetime ('a)
        char_q = None
        if ch == "'":
            char_q = i
        elif ch == "b" and nxt == "'" and (i == 0 or not (src[i - 1].isalnum() or src[i - 1] == "_")):
            char_q = i + 1
        if char_q is not None and char_q + 1 < n:
            after_q = src[char_q + 1]
            if after_q == "\\":
                # Escaped char literal: skip backslash + escaped char before scanning to closing '
                j = char_q + 3
                limit = min(n, char_q + 18)
                while j < limit and src[j] not in ("'", "\n"):
                    j += 1
                if j < n and src[j] == "'":
                    j += 1
                    out.extend(" " for _ in range(j - i))
                    i = j
                    continue
            elif char_q + 2 < n and src[char_q + 2] == "'" and after_q not in ("\n", "'"):
                j = char_q + 3
                out.extend(" " for _ in range(j - i))
                i = j
                continue

        out.append(ch)
        i += 1

    return "".join(out), nondoc_comments


def strip_rust_comments_and_literals(src: str, *, keep_strings: bool = False) -> str:
    clean, _ = scan_rust(src, keep_strings=keep_strings)
    return clean


def cfg_test_line_mask(clean_lines: list[str]) -> list[bool]:
    """Marks lines inside `#[cfg(test)]` items/modules as True."""
    mask = [False] * len(clean_lines)
    n = len(clean_lines)
    i = 0
    cfg_test_re = re.compile(r"#\[\s*cfg\s*\(\s*test\s*\)\s*\]")
    while i < n:
        if not cfg_test_re.search(clean_lines[i]):
            i += 1
            continue
        mask[i] = True
        rem = cfg_test_re.sub("", clean_lines[i], count=1)
        depth = rem.count("{") - rem.count("}")
        saw_brace = rem.count("{") > 0
        if (saw_brace and depth <= 0) or (not saw_brace and ";" in rem and not rem.strip().startswith("#[")):
            i += 1
            continue
        j = i + 1
        while j < n:
            line = clean_lines[j]
            mask[j] = True
            opens = line.count("{")
            closes = line.count("}")
            if opens > 0:
                saw_brace = True
            depth += opens - closes
            if saw_brace:
                if depth <= 0:
                    break
            elif ";" in line and not line.strip().startswith("#["):
                break
            j += 1
        i = j + 1
    return mask


def is_test_rs_file(rel: str) -> bool:
    parts = rel.split("/")
    return "/tests/" in f"/{rel}" or (len(parts) >= 2 and parts[-1] == "tests.rs")


def parse_cli_cmd_variants(main_rs: pathlib.Path) -> list[str]:
    if not main_rs.is_file():
        return []
    clean = strip_rust_comments_and_literals(main_rs.read_text(encoding="utf-8", errors="ignore"))
    m = re.search(r"\benum\s+Cmd\s*\{", clean)
    if not m:
        return []
    pos = m.end()
    depth = 1
    end = pos
    while end < len(clean) and depth > 0:
        if clean[end] == "{":
            depth += 1
        elif clean[end] == "}":
            depth -= 1
        end += 1
    body = clean[pos : max(pos, end - 1)]
    variants: list[str] = []
    brace_depth = 0
    paren_depth = 0
    for raw_line in body.splitlines():
        line = raw_line.strip()
        if brace_depth == 0 and paren_depth == 0 and line and not line.startswith("#["):
            vm = re.match(r"^(?:pub(?:\([^)]*\))?\s+)?([A-Z][A-Za-z0-9_]*)\b", line)
            if vm:
                variants.append(vm.group(1))
        brace_depth += line.count("{") - line.count("}")
        paren_depth += line.count("(") - line.count(")")
    return variants


def pascal_to_kebab_and_snake(name: str) -> tuple[str, str]:
    snake = re.sub(r"(?<!^)(?=[A-Z])", "_", name).lower()
    kebab = snake.replace("_", "-")
    return kebab, snake


# --- 1. Parse root Cargo.toml & discover workspace members ---
root_toml_path = root / "Cargo.toml"
workspace_members: list[str] = []
if tomllib is None:
    add_finding("feature-map-sync", "verifiers/doctor.sh", "Python 3.11+ tomllib is required")
else:
    try:
        root_toml = tomllib.loads(root_toml_path.read_text(encoding="utf-8"))
    except Exception as exc:
        add_finding("feature-map-sync", "Cargo.toml", f"invalid TOML: {exc}")
        root_toml = {}
    ws = root_toml.get("workspace", {})
    raw_members = ws.get("members", []) if isinstance(ws, dict) else []
    for m in raw_members:
        if isinstance(m, str):
            workspace_members.append(m.rstrip("/"))
    unsafe_lint = (
        ws.get("lints", {}).get("rust", {}).get("unsafe_code")
        if isinstance(ws, dict)
        else None
    )
    if unsafe_lint != "forbid":
        add_finding(
            "hygiene-unsafe",
            "Cargo.toml",
            "[workspace.lints.rust].unsafe_code must be \"forbid\"",
        )

# --- 2. Feature Map schema, path integrity, & forward-coverage parity ---
fmap_path = root / "specs" / "feature-map.toml"
fmap_rel = "specs/feature-map.toml"
if not fmap_path.is_file():
    add_finding("feature-map-sync", fmap_rel, "missing canonical specs/feature-map.toml")
elif tomllib is not None:
    try:
        fmap = tomllib.loads(fmap_path.read_text(encoding="utf-8"))
    except Exception as exc:
        add_finding("feature-map-sync", fmap_rel, f"invalid TOML: {exc}")
        fmap = None
    if isinstance(fmap, dict):
        if fmap.get("schema_version") != 1:
            add_finding("feature-map-sync", fmap_rel, "expected schema_version = 1")
        valid_surfaces = {"web", "mobile", "cli", "sdk", "plugin"}
        valid_categories = {
            "package",
            "ui_page",
            "ui_surface",
            "ui_route",
            "mobile_view",
            "mobile_native",
            "cli",
            "workflow",
            "service",
            "tool",
            "overlay",
        }
        valid_tiers = {"core_keep", "opt_in_keep", "candidate_cruft", "deprecated"}
        valid_statuses = {"implemented", "partial", "degraded", "planned", "deprecated"}

        seen_ids: set[str] = set()
        active_mapped_paths: set[str] = set()
        all_mapped_paths: set[str] = set()
        features = fmap.get("feature")
        if not isinstance(features, list) or not features:
            add_finding("feature-map-sync", fmap_rel, "expected non-empty [[feature]] list")
            features = []

        for fe in features:
            if not isinstance(fe, dict):
                add_finding("feature-map-sync", fmap_rel, "[[feature]] entry must be a table")
                continue
            fid = fe.get("id")
            if not isinstance(fid, str) or not re.fullmatch(r"[a-z0-9][a-z0-9._-]{0,127}", fid):
                add_finding("feature-map-sync", fmap_rel, f"invalid feature id {fid!r}")
                continue
            if fid in seen_ids:
                add_finding("feature-map-sync", fmap_rel, f"duplicate feature id `{fid}`")
            seen_ids.add(fid)

            title = fe.get("title")
            if not isinstance(title, str) or not title.strip():
                add_finding("feature-map-sync", fmap_rel, f"`{fid}` missing non-empty title")
            if fe.get("surface") not in valid_surfaces:
                add_finding("feature-map-sync", fmap_rel, f"`{fid}` invalid surface {fe.get('surface')!r}")
            if fe.get("category") not in valid_categories:
                add_finding("feature-map-sync", fmap_rel, f"`{fid}` invalid category {fe.get('category')!r}")
            if fe.get("tier") not in valid_tiers:
                add_finding("feature-map-sync", fmap_rel, f"`{fid}` invalid tier {fe.get('tier')!r}")
            status = fe.get("status")
            if status not in valid_statuses:
                add_finding("feature-map-sync", fmap_rel, f"`{fid}` invalid status {status!r}")
            prio = fe.get("priority")
            if not isinstance(prio, int) or isinstance(prio, bool) or not (0 <= prio <= 4):
                add_finding("feature-map-sync", fmap_rel, f"`{fid}` priority must be 0..=4 (got {prio!r})")

            fps = fe.get("paths")
            if not isinstance(fps, list) or not fps:
                add_finding("feature-map-sync", fmap_rel, f"`{fid}` paths must be a non-empty list")
            else:
                for p in fps:
                    if (
                        not isinstance(p, str)
                        or not p
                        or p.startswith("/")
                        or p.endswith("/")
                        or "\\" in p
                        or ".." in p.split("/")
                    ):
                        add_finding("feature-map-sync", fmap_rel, f"`{fid}` invalid path {p!r}")
                        continue
                    all_mapped_paths.add(p)
                    if status != "planned":
                        active_mapped_paths.add(p)
                    if status in ("implemented", "partial", "degraded") and not (root / p).exists():
                        add_finding("feature-map-sync", fmap_rel, f"`{fid}` missing path on disk: `{p}`")

            tl = fe.get("test_layers")
            if not isinstance(tl, dict):
                add_finding("feature-map-sync", fmap_rel, f"`{fid}` missing [feature.test_layers]")
            else:
                for lk in ("l1_unit", "l2_ui", "l3_e2e"):
                    lv = tl.get(lk)
                    if lv in ("missing", "na"):
                        continue
                    if not isinstance(lv, list) or not lv:
                        add_finding(
                            "feature-map-sync",
                            fmap_rel,
                            f"`{fid}.{lk}` must be 'missing', 'na', or non-empty path list",
                        )
                    else:
                        for tp in lv:
                            if (
                                not isinstance(tp, str)
                                or not tp
                                or tp.startswith("/")
                                or tp.endswith("/")
                                or "\\" in tp
                                or ".." in tp.split("/")
                            ):
                                add_finding(
                                    "feature-map-sync",
                                    fmap_rel,
                                    f"`{fid}.{lk}` invalid test path {tp!r}",
                                )
                            elif status in ("implemented", "partial", "degraded") and not (root / tp).exists():
                                add_finding(
                                    "feature-map-sync",
                                    fmap_rel,
                                    f"`{fid}.{lk}` test path does not exist on disk: `{tp}`",
                                )

        # Forward-coverage 1: every workspace member crate in Cargo.toml
        for member in workspace_members:
            if member not in active_mapped_paths and f"{member}/Cargo.toml" not in active_mapped_paths:
                add_finding(
                    "feature-map-sync",
                    fmap_rel,
                    f"unmapped workspace member `{member}` (register it in {fmap_rel})",
                )

        # Forward-coverage 2: every crate production module file under crates/*/src/
        crates_dir = root / "crates"
        if crates_dir.is_dir():
            for member in workspace_members:
                src_dir = root / member / "src"
                if not src_dir.is_dir():
                    continue
                for mod_file in sorted(src_dir.rglob("*.rs")):
                    rel_mod = mod_file.relative_to(root).as_posix()
                    if mod_file.name in ("lib.rs", "mod.rs"):
                        # Crate/submodule entrypoints are expected to be mapped by their parent or directly.
                        if rel_mod not in active_mapped_paths and member not in active_mapped_paths:
                            add_finding(
                                "feature-map-sync",
                                fmap_rel,
                                f"unmapped crate entrypoint `{rel_mod}`",
                            )
                    elif rel_mod not in active_mapped_paths:
                        add_finding(
                            "feature-map-sync",
                            fmap_rel,
                            f"unmapped source module `{rel_mod}` (add it to `paths` in {fmap_rel})",
                        )

        # Forward-coverage 3: every Cmd subcommand variant in crates/mudroom-cli/src/main.rs
        cli_main = root / "crates" / "mudroom-cli" / "src" / "main.rs"
        if cli_main.is_file():
            cli_variants = parse_cli_cmd_variants(cli_main)
            if not cli_variants:
                add_finding(
                    "feature-map-sync",
                    fmap_rel,
                    "could not locate non-empty `enum Cmd` in crates/mudroom-cli/src/main.rs",
                )
            for variant in cli_variants:
                kebab, snake = pascal_to_kebab_and_snake(variant)
                if f"cli.{kebab}" not in seen_ids and f"cli.{snake}" not in seen_ids:
                    add_finding(
                        "feature-map-sync",
                        fmap_rel,
                        f"unmapped mudroom-cli Cmd::{variant} (expected `cli.{kebab}` in {fmap_rel})",
                    )

        # Forward-coverage 4: every GitHub workflow under .github/workflows/*.{yml,yaml}
        wf_dir = root / ".github" / "workflows"
        if wf_dir.is_dir():
            for wf in sorted(list(wf_dir.glob("*.yml")) + list(wf_dir.glob("*.yaml"))):
                wf_rel = wf.relative_to(root).as_posix()
                if wf_rel not in active_mapped_paths:
                    add_finding(
                        "feature-map-sync",
                        fmap_rel,
                        f"unmapped workflow `{wf_rel}`",
                    )

        # Forward-coverage 5: every specs/*.md (other than specs/README.md)
        specs_fc_dir = root / "specs"
        if specs_fc_dir.is_dir():
            for sp in sorted(specs_fc_dir.glob("*.md")):
                if not sp.is_file() or sp.name == "README.md":
                    continue
                sp_rel = sp.relative_to(root).as_posix()
                if sp_rel not in all_mapped_paths:
                    add_finding(
                        "feature-map-sync",
                        fmap_rel,
                        f"unmapped spec `{sp_rel}` (register it in {fmap_rel})",
                    )

# --- 3. mudroom-core zero-I/O purity ---
core_dir = root / "crates" / "mudroom-core"
if core_dir.is_dir():
    core_toml_path = core_dir / "Cargo.toml"
    banned_core_deps = {
        "ureq",
        "tokio",
        "rusqlite",
        "russh",
        "russh-sftp",
        "smb",
        "smb-server",
        "notify",
        "tempfile",
        "walkdir",
        "tiny_http",
    }

    def check_core_dep_table(table: object, section_label: str) -> None:
        if not isinstance(table, dict):
            return
        for dep, spec in sorted(table.items()):
            pkg_name = spec.get("package") if isinstance(spec, dict) else None
            if dep in banned_core_deps or (isinstance(pkg_name, str) and pkg_name in banned_core_deps):
                bad = pkg_name if isinstance(pkg_name, str) and pkg_name in banned_core_deps else dep
                add_finding(
                    "core-zero-io",
                    "crates/mudroom-core/Cargo.toml",
                    f"mudroom-core [{section_label}] must not depend on I/O crate `{bad}`",
                )

    if core_toml_path.is_file() and tomllib is not None:
        try:
            core_toml = tomllib.loads(core_toml_path.read_text(encoding="utf-8"))
        except Exception as exc:
            add_finding("core-zero-io", "crates/mudroom-core/Cargo.toml", f"invalid TOML: {exc}")
            core_toml = {}
        check_core_dep_table(core_toml.get("dependencies"), "dependencies")
        check_core_dep_table(core_toml.get("build-dependencies"), "build-dependencies")
        targets = core_toml.get("target")
        if isinstance(targets, dict):
            for tname, tcfg in sorted(targets.items()):
                if isinstance(tcfg, dict):
                    check_core_dep_table(tcfg.get("dependencies"), f"target.{tname}.dependencies")
                    check_core_dep_table(tcfg.get("build-dependencies"), f"target.{tname}.build-dependencies")

    core_io_re = re.compile(r"\bstd::(?:fs|net|io|thread|process|env)\b|\b(?:SystemTime|Instant)::now\b")
    core_grouped_std_re = re.compile(r"\buse\s+std\s*::\s*\{([^;]*);", re.DOTALL)
    core_banned_mod_re = re.compile(r"\b(fs|net|io|thread|process|env)\b")
    core_src = core_dir / "src"
    if core_src.is_dir():
        for rs_file in sorted(core_src.rglob("*.rs")):
            rel = rs_file.relative_to(root).as_posix()
            if diff_scoped and rel not in diff_files:
                continue
            raw_text = rs_file.read_text(encoding="utf-8", errors="ignore")
            clean_lines = strip_rust_comments_and_literals(raw_text).splitlines()
            tmask = cfg_test_line_mask(clean_lines)
            prod_lines = [line if not tmask[idx] else "" for idx, line in enumerate(clean_lines)]
            for idx, line in enumerate(prod_lines):
                if not line:
                    continue
                m_io = core_io_re.search(line)
                if m_io:
                    add_finding(
                        "core-zero-io",
                        f"{rel}:{idx + 1}",
                        f"mudroom-core must remain strictly zero-I/O (found `{m_io.group(0)}`)",
                    )
            prod_text = "\n".join(prod_lines)
            for m_grp in core_grouped_std_re.finditer(prod_text):
                m_mod = core_banned_mod_re.search(m_grp.group(1))
                if m_mod:
                    lineno = prod_text[: m_grp.start()].count("\n") + 1
                    add_finding(
                        "core-zero-io",
                        f"{rel}:{lineno}",
                        f"mudroom-core must remain strictly zero-I/O (found `std::{{{m_mod.group(1)}}}`)",
                    )

# --- 4. #![forbid(unsafe_code)], crate lint inheritance, production src/ hygiene, & duplicate #[test] ---
crates_dir = root / "crates"
attr_allow_re = re.compile(r"#!?\s*\[\s*(?:allow|expect)\s*\(([^)]*)\)\s*\]", re.DOTALL)
banned_lint_re = re.compile(r"\b(?:dead_code|clippy::[a-zA-Z0-9_]+)\b")
placeholder_re = re.compile(r"\b(?:unimplemented|todo)!\s*\(")
unsafe_kw_re = re.compile(r"\bunsafe\s*(?:\{|fn\b|impl\b|trait\b|extern\b|\()")
arg_call_re = re.compile(r"\.args?\(")
arg_secret_re = re.compile(r'"[^"]*(?:Authorization:|Bearer\s)')
test_attr_re = re.compile(r"#\[\s*(?:tokio::)?test(?:\([^)]*\))?\s*\]")
test_fn_re = re.compile(r"\b(?:async\s+)?fn\s+([A-Za-z0-9_]+)\s*\(")
test_fn_locs: dict[str, list[tuple[str, int]]] = {}
rust_scan_cache: list[tuple[str, str, list[tuple[int, str]]]] = []

if crates_dir.is_dir():
    for member in workspace_members:
        c_toml = root / member / "Cargo.toml"
        if c_toml.is_file() and tomllib is not None:
            try:
                cdata = tomllib.loads(c_toml.read_text(encoding="utf-8"))
            except Exception:
                cdata = {}
            lints = cdata.get("lints", {})
            ws_lints = isinstance(lints, dict) and lints.get("workspace") is True
            if not ws_lints:
                add_finding(
                    "hygiene-unsafe",
                    f"{member}/Cargo.toml",
                    "crate must inherit `[lints] workspace = true`",
                )
            for ep_name in ("lib.rs", "main.rs"):
                ep = root / member / "src" / ep_name
                if ep.is_file() and "#![forbid(unsafe_code)]" not in ep.read_text(encoding="utf-8", errors="ignore"):
                    add_finding(
                        "hygiene-unsafe",
                        f"{member}/src/{ep_name}",
                        "crate entrypoint must declare `#![forbid(unsafe_code)]`",
                    )

    for rs_file in sorted(crates_dir.rglob("*.rs")):
        rel = rs_file.relative_to(root).as_posix()
        raw_text = rs_file.read_text(encoding="utf-8", errors="ignore")
        raw_lines = raw_text.splitlines()
        clean_text, nondoc_comments = scan_rust(raw_text)
        rust_scan_cache.append((rel, clean_text, nondoc_comments))
        clean_lines = clean_text.splitlines()
        tmask = cfg_test_line_mask(clean_lines)
        is_test_file = is_test_rs_file(rel)

        # Collect #[test] names across ALL crates/*.rs to catch cross-file duplicates
        for idx, line in enumerate(clean_lines):
            if test_attr_re.search(line):
                for j in range(idx + 1, min(len(clean_lines), idx + 8)):
                    m_fn = test_fn_re.search(clean_lines[j])
                    if m_fn:
                        test_fn_locs.setdefault(m_fn.group(1), []).append((rel, j + 1))
                        break

        if diff_scoped and rel not in diff_files:
            continue

        # unsafe keyword check across all Rust code
        for idx, line in enumerate(clean_lines):
            if unsafe_kw_re.search(line):
                add_finding("hygiene-unsafe", f"{rel}:{idx + 1}", "`unsafe` is forbidden across all Mudroom crates")

        if not is_test_file:
            prod_lines = [line if not tmask[idx] else "" for idx, line in enumerate(clean_lines)]
            prod_text = "\n".join(prod_lines)
            for m_allow in attr_allow_re.finditer(prod_text):
                if banned_lint_re.search(m_allow.group(1)):
                    lineno = prod_text[: m_allow.start()].count("\n") + 1
                    add_finding(
                        "hygiene-rust-allow",
                        f"{rel}:{lineno}",
                        "forbidden `#[allow/expect(dead_code | clippy::...)]` in production src/",
                    )
            for idx, line in enumerate(prod_lines):
                if not line:
                    continue
                if placeholder_re.search(line):
                    add_finding(
                        "hygiene-placeholder",
                        f"{rel}:{idx + 1}",
                        "forbidden `unimplemented!()` or `todo!()` placeholder in production src/",
                    )
                if ".arg" in line and arg_call_re.search(line):
                    win = " ".join(
                        raw_lines[k] for k in range(idx, min(len(raw_lines), idx + 4))
                    )
                    tail = win.split(".arg", 1)[1].split(";", 1)[0]
                    if arg_secret_re.search(tail):
                        add_finding(
                            "hygiene-argv-secret",
                            f"{rel}:{idx + 1}",
                            "secret/Authorization passed in subprocess argv",
                        )

for tname, locs in sorted(test_fn_locs.items()):
    distinct_files = sorted({f for f, _ in locs})
    if len(distinct_files) > 1:
        if not diff_scoped or any(f in diff_files for f in distinct_files):
            add_finding(
                "duplicate-tests",
                ", ".join(f"{f}:{ln}" for f, ln in locs),
                f"duplicate #[test] name `{tname}` across files",
            )

# --- 5. Comment hygiene & OSS leak guard ---
bare_marker_re = re.compile(r"\b(TODO|FIXME|HACK|XXX)\b(?:\s*[:\-]|\s|$)")
tracked_ref_re = re.compile(
    r"\b(?:TODO|FIXME|HACK|XXX)\s*\(\s*(?:#\d+|gh-\d+|https?://\S+|[a-zA-Z0-9._-]+)\s*\)"
)

# Split internal terms so this script itself never contains literal internal strings.
oss_leak_re = re.compile(
    r"//(?:" + "de" + r"pot|" + "experi" + r"mental|" + "proto" + r"types|" + "third_" + r"party)/"
    r"|(?<![A-Za-z0-9_.-])" + "goo" + r"gle3(?:/|\b)"
    r"|(?<![A-Za-z0-9_./-])/?goo" + r"gle/(?:src|bin|data)/"
    r"|" + "goo" + r"glers\.com"
    r"|corp\." + "goo" + r"gle"
    r"|" + "goo" + r"gleplex\.com"
    r"|(?:(?<![A-Za-z0-9_./-])|(?<=://))go/[A-Za-z0-9_-]+"
    r"|(?:(?<![A-Za-z0-9_./-])|(?<=://))cl/[0-9]{6,}\b"
    r"|(?:(?<![A-Za-z0-9_./-])|(?<=://))b/[0-9]{6,}\b"
    r"|au" + r"x://"
    r"|\b(?:" + "ta" + r"sk-[0-9]{4,}|po" + r"st-[0-9]{5,}|k" + r"n-[0-9]{5,})\b"
    r"|\b(?:" + "span" + r"ner|bee" + r"keeper|bl" + r"imp"
    r"|ci" + r"tc|stu" + r"bby|bo" + r"rgcfg|gc" + r"ert|pi" + r"per"
    r"|spo" + r"nge2|clo" + r"udtop|uber" + r"proxy)\b",
    re.IGNORECASE,
)

for rel, _clean_text, nondoc_comments in rust_scan_cache:
    if diff_scoped and rel not in diff_files:
        continue
    for lineno, body in nondoc_comments:
        stripped = body.strip()
        if stripped.startswith("SAFETY:"):
            continue
        # Remove URLs before checking bare markers
        no_urls = re.sub(r"https?://\S+", "", stripped)
        if bare_marker_re.search(no_urls) and not tracked_ref_re.search(no_urls):
            add_finding(
                "comment-hygiene",
                f"{rel}:{lineno}",
                "bare TODO/FIXME/HACK/XXX in non-doc comment (use tracked issue ref like `TODO(#123)`)",
            )

# Shell/Python verifier comment hygiene (require tracked issue ref on marker comments)
verifiers_dir = root / "verifiers"
if verifiers_dir.is_dir():
    for vfile in sorted(verifiers_dir.iterdir()):
        if not vfile.is_file() or vfile.suffix not in (".sh", ".py"):
            continue
        rel = vfile.relative_to(root).as_posix()
        if diff_scoped and rel not in diff_files:
            continue
        if vfile.name == "test_verifiers.py":
            # test_verifiers.py constructs mutation payloads via helpers; still checked by OSS leak guard below.
            continue
        for lineno, line in enumerate(vfile.read_text(encoding="utf-8", errors="ignore").splitlines(), 1):
            s = line.lstrip()
            if s.startswith("#") and not s.startswith("#!"):
                no_urls = re.sub(r"https?://\S+", "", s)
                if bare_marker_re.search(no_urls) and not tracked_ref_re.search(no_urls):
                    add_finding(
                        "comment-hygiene",
                        f"{rel}:{lineno}",
                        "bare TODO/FIXME/HACK/XXX in comment",
                    )

# OSS leak guard across docs, specs, verifiers, workflows, and crates
leak_scan_files: list[pathlib.Path] = []
for fixed_rel in ("README.md", "Cargo.toml", "install.sh"):
    p = root / fixed_rel
    if p.is_file():
        leak_scan_files.append(p)
leak_exts = {
    ".md",
    ".toml",
    ".yml",
    ".yaml",
    ".sh",
    ".py",
    ".rs",
    ".txt",
    ".html",
    ".js",
    ".css",
    ".svg",
    ".webmanifest",
    ".json",
}
for scan_dir in (root / "docs", root / "specs", root / "verifiers", root / ".github", crates_dir):
    if scan_dir.is_dir():
        for fp in sorted(scan_dir.rglob("*")):
            if fp.is_file() and fp.suffix in leak_exts:
                leak_scan_files.append(fp)

for fp in leak_scan_files:
    rel = fp.relative_to(root).as_posix()
    if diff_scoped and rel not in diff_files:
        continue
    for lineno, line in enumerate(fp.read_text(encoding="utf-8", errors="ignore").splitlines(), 1):
        m_leak = oss_leak_re.search(line)
        if m_leak:
            add_finding(
                "oss-leak-guard",
                f"{rel}:{lineno}",
                f"forbidden internal reference `{m_leak.group(0)}` in OSS tree",
            )

# --- 6. Specs / README.md / verifiers/README.md link & path integrity ---
required_docs = (
    "README.md",
    "docs/SPEC.md",
    "docs/ADAPTERS.md",
    "specs/README.md",
    "specs/architecture.md",
    "specs/adapters.md",
    "verifiers/README.md",
    "specs/feature-map.toml",
)
for req_doc in required_docs:
    p = root / req_doc
    if not p.is_file() or p.stat().st_size == 0:
        add_finding("docs-dead-paths", req_doc, f"missing or empty required file `{req_doc}`")

md_docs: list[pathlib.Path] = []
if (root / "README.md").is_file():
    md_docs.append(root / "README.md")
for md_dir in (root / "docs", root / "verifiers", root / "specs"):
    if md_dir.is_dir():
        md_docs.extend(sorted(md_dir.glob("*.md")))

md_link_re = re.compile(r"!?\[[^\]]*\]\(([^)\s]+)(?:\s+\"[^\"]*\")?\)")
code_path_re = re.compile(r"`((?:crates|docs|specs|verifiers|\.github)/[A-Za-z0-9_./-]+)`")

for md_file in md_docs:
    rel_md = md_file.relative_to(root).as_posix()
    if diff_scoped and rel_md not in diff_files:
        continue
    lines = md_file.read_text(encoding="utf-8", errors="ignore").splitlines()
    in_fence = False
    for lineno, line in enumerate(lines, 1):
        if line.lstrip().startswith("```"):
            in_fence = not in_fence
            continue
        if in_fence:
            continue
        for m_link in md_link_re.finditer(line):
            target = m_link.group(1)
            if target.startswith(("http://", "https://", "mailto:", "#")):
                continue
            target_no_frag = target.split("#", 1)[0]
            if not target_no_frag:
                continue
            resolved = (md_file.parent / target_no_frag).resolve()
            try:
                resolved.relative_to(root)
            except ValueError:
                add_finding("docs-dead-paths", f"{rel_md}:{lineno}", f"link escapes repository root: `{target}`")
                continue
            if not resolved.exists():
                add_finding("docs-dead-paths", f"{rel_md}:{lineno}", f"broken relative link target `{target}`")

        for m_cp in code_path_re.finditer(line):
            cited = m_cp.group(1).rstrip("/")
            if any(ch in cited for ch in ("*", "{", "}", "<", ">")) or "..." in cited:
                continue
            if not (root / cited).exists():
                add_finding("docs-dead-paths", f"{rel_md}:{lineno}", f"cited path `{cited}` does not exist on disk")

# Also check for 0-byte files or stray .orig/.rej artifacts across the repo
skip_dirs = {".git", "target", "__pycache__", "node_modules"}
for dp, dns, fns in os.walk(root):
    dns[:] = sorted(d for d in dns if d not in skip_dirs)
    for fn in sorted(fns):
        fp = pathlib.Path(dp) / fn
        rel = fp.relative_to(root).as_posix()
        if fn.endswith((".orig", ".rej")):
            add_finding("docs-dead-paths", rel, f"stray merge artifact `{rel}`")
        elif fn.endswith(".md") and fp.stat().st_size == 0:
            add_finding("docs-dead-paths", rel, f"0-byte Markdown file `{rel}`")

# --- 7. specs-index-sync (specs/*.md YAML frontmatter schema & 1:1 bijection with specs/README.md) ---
specs_dir = root / "specs"
if specs_dir.is_dir():
    SPEC_STATUSES = ("draft", "review", "active", "landed")
    SPEC_REQUIRED_KEYS = ("title", "status", "summary", "updated")
    spec_slug_re = re.compile(r"^[a-z0-9]+(?:-[a-z0-9]+)*\.md$")
    spec_kv_re = re.compile(r"^([a-z][a-z0-9_-]*):(?:\s+(.*)|\s*)$")
    spec_date_re = re.compile(r"^\d{4}-\d{2}-\d{2}$")
    spec_files: set[str] = set()
    spec_meta: dict[str, tuple[str, str, str]] = {}

    for sp in sorted(specs_dir.glob("*.md")):
        if not sp.is_file() or sp.name == "README.md":
            continue
        spec_files.add(sp.name)
        rel_sp = sp.relative_to(root).as_posix()
        if not spec_slug_re.match(sp.name):
            add_finding(
                "specs-index-sync",
                rel_sp,
                f"spec filename `{sp.name}` must be lowercase kebab-case `<slug>.md`",
            )
        sp_lines = sp.read_text(encoding="utf-8", errors="ignore").splitlines()
        if not sp_lines or sp_lines[0].strip() != "---":
            add_finding("specs-index-sync", f"{rel_sp}:1", "missing opening YAML frontmatter `---`")
            continue
        end_idx = None
        for idx in range(1, len(sp_lines)):
            if sp_lines[idx].strip() == "---":
                end_idx = idx
                break
        if end_idx is None:
            add_finding(
                "specs-index-sync",
                f"{rel_sp}:1",
                "unclosed YAML frontmatter (missing closing `---`)",
            )
            continue
        fm: dict[str, str] = {}
        fm_ok = True
        for idx in range(1, end_idx):
            raw_fm = sp_lines[idx]
            if not raw_fm.strip() or raw_fm.lstrip().startswith("#"):
                continue
            m_kv = spec_kv_re.match(raw_fm)
            if not m_kv:
                add_finding(
                    "specs-index-sync",
                    f"{rel_sp}:{idx + 1}",
                    f"malformed single-line frontmatter entry `{raw_fm.strip()}`",
                )
                fm_ok = False
                continue
            k = m_kv.group(1)
            v = (m_kv.group(2) or "").strip()
            if k in fm:
                add_finding(
                    "specs-index-sync",
                    f"{rel_sp}:{idx + 1}",
                    f"duplicate frontmatter key `{k}`",
                )
                fm_ok = False
                continue
            if v in ("|", "|-", "|+", ">", ">-", ">+"):
                add_finding(
                    "specs-index-sync",
                    f"{rel_sp}:{idx + 1}",
                    f"frontmatter key `{k}` must be a single-line scalar",
                )
                fm_ok = False
                continue
            if len(v) >= 2 and v[0] == v[-1] and v[0] in ("'", '"'):
                v = v[1:-1].strip()
            fm[k] = v
        for req_k in SPEC_REQUIRED_KEYS:
            if not fm.get(req_k):
                add_finding(
                    "specs-index-sync",
                    rel_sp,
                    f"missing or empty required frontmatter key `{req_k}`",
                )
                fm_ok = False
        summary_val = fm.get("summary", "")
        if summary_val and re.search(r"(?<!\\)\|", summary_val):
            add_finding(
                "specs-index-sync",
                rel_sp,
                "frontmatter `summary` must not contain unescaped `|` (breaks index table columns)",
            )
            fm_ok = False
        st = fm.get("status", "")
        if st and st not in SPEC_STATUSES:
            add_finding(
                "specs-index-sync",
                rel_sp,
                f"invalid status `{st}` (expected one of {', '.join(SPEC_STATUSES)})",
            )
            fm_ok = False
        upd = fm.get("updated", "")
        if upd:
            valid_date = bool(spec_date_re.match(upd))
            if valid_date:
                try:
                    datetime.date.fromisoformat(upd)
                except ValueError:
                    valid_date = False
            if not valid_date:
                add_finding(
                    "specs-index-sync",
                    rel_sp,
                    f"invalid updated date `{upd}` (expected valid YYYY-MM-DD)",
                )
                fm_ok = False
        if fm_ok:
            spec_meta[sp.name] = (st, fm["summary"], upd)

    specs_readme = specs_dir / "README.md"
    if not specs_readme.is_file():
        add_finding("specs-index-sync", "specs/README.md", "missing specs/README.md index")
    else:
        rm_lines = specs_readme.read_text(encoding="utf-8", errors="ignore").splitlines()
        in_index = False
        saw_index = False
        in_fence = False
        cur_section: str | None = None
        seen_sections: set[str] = set()
        indexed: dict[str, tuple[str, str, str, int]] = {}
        sec_re = re.compile(r"^###\s+`([a-z]+)`\s*$")
        row_re = re.compile(r"^\|\s*\[`([^`]+)`\]\((?:\./)?([^)]+)\)\s*\|\s*(.*?)\s*\|\s*(\S+)\s*\|$")
        sep_re = re.compile(r"^\|\s*:?-{3,}:?\s*\|\s*:?-{3,}:?\s*\|\s*:?-{3,}:?\s*\|$")
        hdr_re = re.compile(r"^\|\s*Spec\s*\|\s*Summary\s*\|\s*Updated\s*\|$")
        for lineno, raw_rm in enumerate(rm_lines, 1):
            s_rm = raw_rm.strip()
            if s_rm.startswith(("```", "~~~")):
                in_fence = not in_fence
                continue
            if in_fence:
                continue
            if s_rm == "## Index":
                in_index = True
                saw_index = True
                cur_section = None
                continue
            if in_index and s_rm.startswith("## "):
                in_index = False
                cur_section = None
                continue
            if not in_index:
                continue
            if s_rm.startswith("### "):
                m_sec = sec_re.match(s_rm)
                if not m_sec or m_sec.group(1) not in SPEC_STATUSES:
                    add_finding(
                        "specs-index-sync",
                        f"specs/README.md:{lineno}",
                        f"unexpected index section `{s_rm}` (expected ### `draft|review|active|landed`)",
                    )
                    cur_section = None
                else:
                    cur_section = m_sec.group(1)
                    if cur_section in seen_sections:
                        add_finding(
                            "specs-index-sync",
                            f"specs/README.md:{lineno}",
                            f"duplicate index section `{cur_section}`",
                        )
                    seen_sections.add(cur_section)
                continue
            if s_rm.startswith("|"):
                if hdr_re.match(s_rm) or sep_re.match(s_rm):
                    continue
                m_row = row_re.match(s_rm)
                if not m_row or cur_section is None:
                    add_finding(
                        "specs-index-sync",
                        f"specs/README.md:{lineno}",
                        f"malformed spec index row `{s_rm}`",
                    )
                    continue
                label, target, row_summary, row_updated = m_row.groups()
                if label != target:
                    add_finding(
                        "specs-index-sync",
                        f"specs/README.md:{lineno}",
                        f"index link label `{label}` does not match target `{target}`",
                    )
                if target in indexed:
                    add_finding(
                        "specs-index-sync",
                        f"specs/README.md:{lineno}",
                        f"duplicate index entry for `{target}` (first at line {indexed[target][3]})",
                    )
                    continue
                indexed[target] = (cur_section, row_summary, row_updated, lineno)
        if not saw_index:
            add_finding("specs-index-sync", "specs/README.md", "missing `## Index` heading")
        else:
            for req_sec in SPEC_STATUSES:
                if req_sec not in seen_sections:
                    add_finding(
                        "specs-index-sync",
                        "specs/README.md",
                        f"missing `### `{req_sec}`` section under `## Index`",
                    )
        for name in sorted(spec_files):
            if name not in indexed:
                add_finding("specs-index-sync", f"specs/{name}", "missing from specs/README.md index")
            elif name in spec_meta:
                st, summ, upd = spec_meta[name]
                row_sec, row_summ, row_upd, row_ln = indexed[name]
                if row_sec != st:
                    add_finding(
                        "specs-index-sync",
                        f"specs/README.md:{row_ln}",
                        f"`{name}` indexed under `{row_sec}` but frontmatter status is `{st}`",
                    )
                if row_summ != summ:
                    add_finding(
                        "specs-index-sync",
                        f"specs/README.md:{row_ln}",
                        f"`{name}` summary mismatch vs frontmatter",
                    )
                if row_upd != upd:
                    add_finding(
                        "specs-index-sync",
                        f"specs/README.md:{row_ln}",
                        f"`{name}` updated mismatch (`{row_upd}` vs frontmatter `{upd}`)",
                    )
        for name in sorted(indexed):
            if name not in spec_files:
                add_finding(
                    "specs-index-sync",
                    f"specs/README.md:{indexed[name][3]}",
                    f"indexed spec `specs/{name}` does not exist on disk",
                )

if not findings:
    print("  ✓ All static architecture, feature-map, hygiene, & doc gates passed [STRICT]")
    sys.exit(0)

by_cat: dict[str, list[tuple[str, str]]] = {}
for cat, loc, detail in findings:
    by_cat.setdefault(cat, []).append((loc, detail))
for cat, items in by_cat.items():
    print(f"  ✗ [{cat}] {len(items)} finding(s):", file=sys.stderr)
    lim = len(items) if verbose else min(10, len(items))
    for loc, detail in items[:lim]:
        print(f"      - {loc}: {detail}", file=sys.stderr)
sys.exit(1)
PY

if [[ "${SKIP_CARGO}" != "1" && "${DOCTOR_RUN_WASM}" == "1" ]]; then
  # shellcheck source=_cargo_env.sh
  source "${SCRIPT_DIR}/_cargo_env.sh"
  scope_cargo_target_dir "${ROOT}"

  HAS_WASM32=0
  if command -v rustup >/dev/null 2>&1; then
    if rustup target list --installed 2>/dev/null | grep -qx "wasm32-unknown-unknown"; then
      HAS_WASM32=1
    fi
  fi
  if [[ "${HAS_WASM32}" == "1" ]]; then
    OFFLINE_FLAG=()
    if [[ "${CARGO_OFFLINE:-0}" == "1" ]]; then
      OFFLINE_FLAG=(--offline)
    fi
    LOCK_FLAG=()
    if [[ -f "${ROOT}/Cargo.lock" ]]; then
      LOCK_FLAG=(--locked)
    fi
    (
      cd "${ROOT}"
      cargo check -q ${OFFLINE_FLAG[@]+"${OFFLINE_FLAG[@]}"} ${LOCK_FLAG[@]+"${LOCK_FLAG[@]}"} -p mudroom-core --target wasm32-unknown-unknown
    )
    echo "  ✓ mudroom-core wasm32-unknown-unknown check passed"
  elif [[ "${REQUIRE_WASM32:-0}" == "1" || "${CI:-}" == "true" ]]; then
    echo "  ✗ wasm32-unknown-unknown target not installed (required in CI / REQUIRE_WASM32=1)" >&2
    exit 1
  else
    echo "  ⚠ wasm32-unknown-unknown target not installed; skipping wasm32 check (set REQUIRE_WASM32=1 to enforce)"
  fi
fi

echo "  ✓ Stage 0 doctor checks passed"
