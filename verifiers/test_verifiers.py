#!/usr/bin/env python3
"""Deterministic regression & mutation self-tests for verifiers/doctor.sh."""

from __future__ import annotations

import pathlib
import shutil
import subprocess
import tempfile
import unittest

ROOT = pathlib.Path(__file__).resolve().parent.parent
DOCTOR = ROOT / "verifiers" / "doctor.sh"


def run_doctor(target_root: pathlib.Path, *extra_args: str) -> subprocess.CompletedProcess[str]:
    return subprocess.run(
        ["bash", str(DOCTOR), "--root", str(target_root), "--strict", "--skip-cargo", *extra_args],
        text=True,
        capture_output=True,
        check=False,
    )


def copy_repo_subset(dst: pathlib.Path) -> None:
    """Copies tracked workspace layout (without .git/target) into a temp directory."""
    for rel in ("Cargo.toml", "LICENSE", "README.md"):
        shutil.copy2(ROOT / rel, dst / rel)
    for folder in ("crates", "docs", "specs", "verifiers", ".github"):
        shutil.copytree(
            ROOT / folder,
            dst / folder,
            ignore=shutil.ignore_patterns(".git", "target", "__pycache__"),
        )


class VerifierDoctorTests(unittest.TestCase):
    def test_real_repo_passes_strict(self) -> None:
        res = run_doctor(ROOT)
        self.assertEqual(res.returncode, 0, msg=f"stdout:\n{res.stdout}\nstderr:\n{res.stderr}")

    def test_unmutated_copy_passes_strict(self) -> None:
        with tempfile.TemporaryDirectory(prefix="mudroom_doc_clean_") as tmp:
            troot = pathlib.Path(tmp)
            copy_repo_subset(troot)
            res = run_doctor(troot)
            self.assertEqual(res.returncode, 0, msg=f"stdout:\n{res.stdout}\nstderr:\n{res.stderr}")

    def test_unmapped_workspace_crate_fails(self) -> None:
        with tempfile.TemporaryDirectory(prefix="mudroom_doc_crate_") as tmp:
            troot = pathlib.Path(tmp)
            copy_repo_subset(troot)
            new_crate = troot / "crates" / "mudroom-extra"
            (new_crate / "src").mkdir(parents=True)
            (new_crate / "Cargo.toml").write_text(
                '[package]\nname = "mudroom-extra"\nversion = "0.1.0"\nedition = "2024"\n'
                '[lints]\nworkspace = true\n',
                encoding="utf-8",
            )
            (new_crate / "src" / "lib.rs").write_text("#![forbid(unsafe_code)]\n", encoding="utf-8")
            ct = (troot / "Cargo.toml").read_text(encoding="utf-8")
            (troot / "Cargo.toml").write_text(
                ct.replace('"crates/mudroom-cli",', '"crates/mudroom-cli",\n    "crates/mudroom-extra",'),
                encoding="utf-8",
            )
            res = run_doctor(troot)
            self.assertNotEqual(res.returncode, 0)
            self.assertIn("mudroom-extra", res.stderr)

    def test_unmapped_transport_module_fails(self) -> None:
        with tempfile.TemporaryDirectory(prefix="mudroom_doc_mod_") as tmp:
            troot = pathlib.Path(tmp)
            copy_repo_subset(troot)
            (troot / "crates" / "mudroom-transport" / "src" / "cloud" / "r2_extra.rs").write_text(
                "pub struct R2Extra;\n",
                encoding="utf-8",
            )
            res = run_doctor(troot)
            self.assertNotEqual(res.returncode, 0)
            self.assertIn("r2_extra.rs", res.stderr)

    def test_unmapped_cli_subcommand_fails(self) -> None:
        with tempfile.TemporaryDirectory(prefix="mudroom_doc_cmd_") as tmp:
            troot = pathlib.Path(tmp)
            copy_repo_subset(troot)
            main_rs = troot / "crates" / "mudroom-cli" / "src" / "main.rs"
            src = main_rs.read_text(encoding="utf-8")
            main_rs.write_text(
                src.replace("Doctor(doctor::DoctorArgs),", "Doctor(doctor::DoctorArgs),\n    VerifyCatalog,"),
                encoding="utf-8",
            )
            res = run_doctor(troot)
            self.assertNotEqual(res.returncode, 0)
            self.assertIn("cli.verify-catalog", res.stderr)

    def test_dead_feature_map_path_fails(self) -> None:
        with tempfile.TemporaryDirectory(prefix="mudroom_doc_dead_") as tmp:
            troot = pathlib.Path(tmp)
            copy_repo_subset(troot)
            fmap = troot / "specs" / "feature-map.toml"
            fmap.write_text(
                fmap.read_text(encoding="utf-8").replace(
                    '"crates/mudroom-core/src/domain.rs"',
                    '"crates/mudroom-core/src/nonexistent.rs"',
                ),
                encoding="utf-8",
            )
            res = run_doctor(troot)
            self.assertNotEqual(res.returncode, 0)
            self.assertIn("nonexistent.rs", res.stderr)

    def test_core_std_fs_and_grouped_imports_and_target_deps_banned(self) -> None:
        with tempfile.TemporaryDirectory(prefix="mudroom_doc_io_") as tmp:
            troot = pathlib.Path(tmp)
            copy_repo_subset(troot)
            dom = troot / "crates" / "mudroom-core" / "src" / "domain.rs"
            dom.write_text(
                "use std::{collections::{BTreeMap, BTreeSet}, fs};\n" + dom.read_text(encoding="utf-8"),
                encoding="utf-8",
            )
            core_toml = troot / "crates" / "mudroom-core" / "Cargo.toml"
            core_toml.write_text(
                core_toml.read_text(encoding="utf-8")
                + '\n[target."cfg(unix)".dependencies]\nrenamed_io = { package = "tokio", version = "1" }\n',
                encoding="utf-8",
            )
            res = run_doctor(troot)
            self.assertNotEqual(res.returncode, 0)
            self.assertIn("core-zero-io", res.stderr)
            self.assertIn("domain.rs:1", res.stderr)
            self.assertIn("tokio", res.stderr)

    def test_allow_variants_and_bare_todo_after_char_literal_and_oss_leak_fail(self) -> None:
        with tempfile.TemporaryDirectory(prefix="mudroom_doc_hyg_") as tmp:
            troot = pathlib.Path(tmp)
            copy_repo_subset(troot)
            file_rs = troot / "crates" / "mudroom-transport" / "src" / "file.rs"
            # Construct leak patterns via concatenation so this test file itself stays OSS-pure.
            corp_toks = [
                "//" + "de" + "pot/goo" + "gle3/foo",
                "host.c." + "goo" + "glers.com",
                "http://go" + "/my-short-link",
                "spo" + "nge2/invocations/1",
                "au" + "x://k" + "n-12345",
                "ta" + "sk-1234",
                "po" + "st-12345",
                "clo" + "udtop",
                "uber" + "proxy",
            ]
            bare_marker = "TO" + "DO: fix later"
            file_rs.write_text(
                "#![allow(unused_imports, dead_code)]\n"
                + file_rs.read_text(encoding="utf-8")
                + "\n#[allow(clippy::too_many_arguments, reason = \"legacy\")]\nfn f1() {}\n"
                + "\n#[expect(dead_code)]\nfn f2() {}\n"
                + f"// {bare_marker}\n"
                + "\n".join(f"// {t}" for t in corp_toks)
                + "\n",
                encoding="utf-8",
            )
            xmp_rs = troot / "crates" / "mudroom-catalog" / "src" / "xmp.rs"
            xmp_rs.write_text(
                xmp_rs.read_text(encoding="utf-8")
                + f"\nfn char_lit_probe() {{ let _ = ('\"', '\\''); }}\n// {bare_marker}\n",
                encoding="utf-8",
            )
            res = run_doctor(troot)
            self.assertNotEqual(res.returncode, 0)
            self.assertIn("[hygiene-rust-allow] 3 finding(s)", res.stderr)
            self.assertIn("file.rs:1", res.stderr)
            self.assertIn("xmp.rs:", res.stderr)
            self.assertIn("[comment-hygiene] 2 finding(s)", res.stderr)
            self.assertIn("[oss-leak-guard] 9 finding(s)", res.stderr)

    def test_public_google_urls_do_not_false_positive(self) -> None:
        with tempfile.TemporaryDirectory(prefix="mudroom_doc_puburl_") as tmp:
            troot = pathlib.Path(tmp)
            copy_repo_subset(troot)
            doc = troot / "docs" / "SPEC.md"
            doc.write_text(
                doc.read_text(encoding="utf-8")
                + "\nPublic links: https://github.com/google/flatbuffers, https://example.com/oauth/google/callback, https://example.com/go/docs, and `.cargo/config.toml`.\n",
                encoding="utf-8",
            )
            res = run_doctor(troot)
            self.assertEqual(res.returncode, 0, msg=f"stdout:\n{res.stdout}\nstderr:\n{res.stderr}")

    def test_duplicate_test_name_fails(self) -> None:
        with tempfile.TemporaryDirectory(prefix="mudroom_doc_dup_") as tmp:
            troot = pathlib.Path(tmp)
            copy_repo_subset(troot)
            t2 = troot / "crates" / "mudroom-core" / "tests" / "box_onedrive.rs"
            t2.write_text(
                t2.read_text(encoding="utf-8") + "\n#[test]\nfn asset_id_round_trip() {}\n",
                encoding="utf-8",
            )
            res = run_doctor(troot)
            self.assertNotEqual(res.returncode, 0)
            self.assertIn("duplicate-tests", res.stderr)

    def test_broken_doc_link_fails(self) -> None:
        with tempfile.TemporaryDirectory(prefix="mudroom_doc_link_") as tmp:
            troot = pathlib.Path(tmp)
            copy_repo_subset(troot)
            spec = troot / "docs" / "SPEC.md"
            spec.write_text(
                spec.read_text(encoding="utf-8") + "\nSee [missing](NO_SUCH_DOC.md).\n",
                encoding="utf-8",
            )
            res = run_doctor(troot)
            self.assertNotEqual(res.returncode, 0)
            self.assertIn("docs-dead-paths", res.stderr)
            self.assertIn("NO_SUCH_DOC.md", res.stderr)


if __name__ == "__main__":
    unittest.main(verbosity=2)
