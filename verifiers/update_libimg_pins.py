#!/usr/bin/env python3
"""Idempotently inspect and update libimg git `rev` pins across workspace manifests."""

from __future__ import annotations

import argparse
import json
import pathlib
import re
import sys
import tomllib
from dataclasses import dataclass

LIBIMG_REPO_URL = "https://github.com/libimg/libimg"
SHA40_RE = re.compile(r"^[0-9a-f]{40}$")
LIBIMG_GIT_LINE_RE = re.compile(
    r'^\s*libimg-[A-Za-z0-9_-]+\s*=\s*\{[^}]*?\bgit\s*=\s*"'
    r'https://github\.com/libimg/libimg(?:\.git)?"'
)
REV_ASSIGN_RE = re.compile(r'(\brev\s*=\s*")([0-9a-fA-F]{7,40})(")')

MANIFEST_SPECS: tuple[tuple[str, tuple[str, ...]], ...] = (
    ("Cargo.toml", ("workspace", "dependencies")),
    ("fuzz/Cargo.toml", ("dependencies",)),
)


@dataclass(frozen=True)
class PinEntry:
    manifest: str
    package: str
    rev: str


def _normalize_git_url(url: str) -> str:
    return url.strip().rstrip("/").removesuffix(".git")


def validate_rev(rev: str) -> str:
    normalized = rev.strip().lower()
    if not SHA40_RE.fullmatch(normalized):
        raise ValueError(f"target libimg rev must be a 40-char lowercase hex SHA, got {rev!r}")
    return normalized


def read_pins(root: pathlib.Path) -> list[PinEntry]:
    pins: list[PinEntry] = []
    for rel_path, table_path in MANIFEST_SPECS:
        manifest_path = root / rel_path
        if not manifest_path.is_file():
            raise FileNotFoundError(f"missing manifest {rel_path}")
        data = tomllib.loads(manifest_path.read_text(encoding="utf-8"))
        table: object = data
        for key in table_path:
            if not isinstance(table, dict) or key not in table:
                table = {}
                break
            table = table[key]
        if not isinstance(table, dict):
            raise ValueError(f"{rel_path}: expected table at {'.'.join(table_path)}")
        for pkg_name, spec in sorted(table.items()):
            if not isinstance(spec, dict):
                continue
            git_url = spec.get("git")
            if not isinstance(git_url, str):
                continue
            if _normalize_git_url(git_url) != LIBIMG_REPO_URL:
                continue
            rev = spec.get("rev")
            if not isinstance(rev, str) or not SHA40_RE.fullmatch(rev.strip().lower()):
                raise ValueError(
                    f"{rel_path}: dependency {pkg_name!r} from {LIBIMG_REPO_URL} must pin a 40-char rev (got {rev!r})"
                )
            pins.append(PinEntry(manifest=rel_path, package=pkg_name, rev=rev.strip().lower()))
    if not pins:
        raise ValueError("no libimg git dependencies found in Cargo.toml or fuzz/Cargo.toml")
    return pins


def rewrite_manifest_pins(manifest_path: pathlib.Path, target_rev: str) -> bool:
    original = manifest_path.read_text(encoding="utf-8")
    had_trailing_newline = original.endswith("\n")
    out_lines: list[str] = []
    changed = False
    for line in original.splitlines():
        if LIBIMG_GIT_LINE_RE.search(line):
            rev_match = REV_ASSIGN_RE.search(line)
            if rev_match and rev_match.group(2).lower() != target_rev:
                changed = True
                line = REV_ASSIGN_RE.sub(rf"\g<1>{target_rev}\g<3>", line, count=1)
        out_lines.append(line)
    if not changed:
        return False
    updated = "\n".join(out_lines) + ("\n" if had_trailing_newline else "")
    manifest_path.write_text(updated, encoding="utf-8")
    return True


def update_pins(root: pathlib.Path, target_rev: str, *, dry_run: bool = False) -> dict[str, object]:
    target = validate_rev(target_rev)
    before = read_pins(root)
    old_revs = sorted({entry.rev for entry in before})
    packages = sorted({entry.package for entry in before})
    changed = any(entry.rev != target for entry in before)

    if changed and not dry_run:
        for rel_path, _ in MANIFEST_SPECS:
            rewrite_manifest_pins(root / rel_path, target)
        after = read_pins(root)
        bad = [entry for entry in after if entry.rev != target]
        if bad:
            details = ", ".join(f"{e.manifest}:{e.package}={e.rev}" for e in bad)
            raise RuntimeError(f"partial libimg rev update detected after rewrite: {details}")

    return {
        "changed": changed,
        "old_rev": old_revs[0] if len(old_revs) == 1 else ",".join(old_revs),
        "new_rev": target,
        "packages": packages,
        "manifests": [rel for rel, _ in MANIFEST_SPECS],
    }


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--root", type=pathlib.Path, default=pathlib.Path("."))
    parser.add_argument("--rev", help="Target 40-char libimg git commit SHA")
    parser.add_argument("--dry-run", action="store_true", help="Compute diff without modifying files")
    parser.add_argument("--check-current", action="store_true", help="Verify all manifests share one rev and print it")
    parser.add_argument("--format", choices=("json", "github-output"), default="json")
    args = parser.parse_args(argv)

    root = args.root.resolve()
    if args.check_current:
        pins = read_pins(root)
        revs = sorted({p.rev for p in pins})
        if len(revs) != 1:
            details = ", ".join(f"{p.manifest}:{p.package}={p.rev}" for p in pins)
            print(f"inconsistent libimg revs across manifests: {details}", file=sys.stderr)
            return 1
        print(revs[0])
        return 0

    if not args.rev:
        parser.error("--rev is required unless --check-current is set")

    result = update_pins(root, args.rev, dry_run=args.dry_run)
    if args.format == "github-output":
        print(f"changed={'true' if result['changed'] else 'false'}")
        print(f"old_rev={result['old_rev']}")
        print(f"new_rev={result['new_rev']}")
        print(f"packages={' '.join(result['packages'])}")
    else:
        print(json.dumps(result, indent=2))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
