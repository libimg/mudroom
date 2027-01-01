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
    for rel in ("Cargo.toml", "LICENSE", "README.md", "install.sh", "todo.md"):
        src = ROOT / rel
        if src.is_file():
            shutil.copy2(src, dst / rel)
    for folder in ("crates", "docs", "specs", "verifiers", ".github", "web", "api", "sdk"):
        if (ROOT / folder).is_dir():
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
            (troot / "crates" / "mudroom-io" / "src" / "cloud" / "r2_extra.rs").write_text(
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
            file_rs = troot / "crates" / "mudroom-io" / "src" / "file.rs"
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

    def test_specs_missing_frontmatter_and_unindexed_file_fail(self) -> None:
        with tempfile.TemporaryDirectory(prefix="mudroom_specs_nofm_") as tmp:
            troot = pathlib.Path(tmp)
            copy_repo_subset(troot)
            (troot / "specs" / "orphan.md").write_text("# Orphan\n\nNo frontmatter.\n", encoding="utf-8")
            res = run_doctor(troot)
            self.assertNotEqual(res.returncode, 0)
            self.assertIn("specs-index-sync", res.stderr)
            self.assertIn("missing opening YAML frontmatter", res.stderr)
            self.assertIn("missing from specs/README.md index", res.stderr)

    def test_specs_invalid_status_and_invalid_date_and_pipe_summary_fail(self) -> None:
        with tempfile.TemporaryDirectory(prefix="mudroom_specs_badmeta_") as tmp:
            troot = pathlib.Path(tmp)
            copy_repo_subset(troot)
            sample = troot / "specs" / "sample-spec.md"
            sample.write_text(
                "---\n"
                "title: Sample Spec\n"
                "status: wip\n"
                "summary: Bad | summary pipe.\n"
                "updated: 2026-99-99\n"
                "---\n\n# Sample\n",
                encoding="utf-8",
            )
            rm = troot / "specs" / "README.md"
            rm.write_text(
                rm.read_text(encoding="utf-8").replace(
                    "### `draft`\n",
                    "### `draft`\n\n| Spec | Summary | Updated |\n|---|---|---|\n| [`sample-spec.md`](sample-spec.md) | Bad \\| summary pipe. | 2026-99-99 |\n",
                ),
                encoding="utf-8",
            )
            res = run_doctor(troot)
            self.assertNotEqual(res.returncode, 0)
            self.assertIn("specs-index-sync", res.stderr)
            self.assertIn("invalid status `wip`", res.stderr)
            self.assertIn("invalid updated date `2026-99-99`", res.stderr)
            self.assertIn("unescaped `|`", res.stderr)

    def test_specs_table_status_summary_and_date_mismatch_fail(self) -> None:
        with tempfile.TemporaryDirectory(prefix="mudroom_specs_mismatch_") as tmp:
            troot = pathlib.Path(tmp)
            copy_repo_subset(troot)
            alpha = troot / "specs" / "sample-alpha.md"
            alpha.write_text(
                "---\n"
                "title: Sample Alpha\n"
                "status: review\n"
                "summary: Alpha canonical summary.\n"
                "updated: 2026-12-30\n"
                "---\n\n# Alpha\n",
                encoding="utf-8",
            )
            beta = troot / "specs" / "sample-beta.md"
            beta.write_text(
                "---\n"
                "title: Sample Beta\n"
                "status: draft\n"
                "summary: Beta canonical summary.\n"
                "updated: 2026-12-30\n"
                "---\n\n# Beta\n",
                encoding="utf-8",
            )
            rm = troot / "specs" / "README.md"
            rm_text = rm.read_text(encoding="utf-8")
            rm_text = rm_text.replace(
                "### `draft`\n",
                "### `draft`\n\n| Spec | Summary | Updated |\n|---|---|---|\n"
                "| [`sample-alpha.md`](sample-alpha.md) | Alpha canonical summary. | 2026-12-30 |\n"
                "| [`sample-beta.md`](sample-beta.md) | Stale summary text. | 2025-01-01 |\n"
                "| [`ghost-spec.md`](ghost-spec.md) | Does not exist on disk. | 2026-12-30 |\n",
            )
            rm.write_text(rm_text, encoding="utf-8")
            res = run_doctor(troot)
            self.assertNotEqual(res.returncode, 0)
            self.assertIn("specs-index-sync", res.stderr)
            self.assertIn("`sample-alpha.md` indexed under `draft` but frontmatter status is `review`", res.stderr)
            self.assertIn("`sample-beta.md` summary mismatch vs frontmatter", res.stderr)
            self.assertIn("`sample-beta.md` updated mismatch", res.stderr)
            self.assertIn("indexed spec `specs/ghost-spec.md` does not exist on disk", res.stderr)

    def test_specs_oss_leak_guard_fails(self) -> None:
        with tempfile.TemporaryDirectory(prefix="mudroom_specs_leak_") as tmp:
            troot = pathlib.Path(tmp)
            copy_repo_subset(troot)
            ps = troot / "specs" / "people-search.md"
            leak = "//" + "de" + "pot/goo" + "gle3/internal"
            ps.write_text(ps.read_text(encoding="utf-8") + f"\nRef: {leak}\n", encoding="utf-8")
            res = run_doctor(troot)
            self.assertNotEqual(res.returncode, 0)
            self.assertIn("oss-leak-guard", res.stderr)
            self.assertIn("specs/people-search.md", res.stderr)

    def test_unmapped_spec_fails(self) -> None:
        with tempfile.TemporaryDirectory(prefix="mudroom_specs_unmapped_") as tmp:
            troot = pathlib.Path(tmp)
            copy_repo_subset(troot)
            extra_spec = troot / "specs" / "unmapped-spec.md"
            extra_spec.write_text(
                "---\n"
                "title: Unmapped Spec\n"
                "status: draft\n"
                "summary: Synthetic unmapped spec for verifier test.\n"
                "updated: 2026-12-30\n"
                "---\n\n# Unmapped Spec\n",
                encoding="utf-8",
            )
            rm = troot / "specs" / "README.md"
            rm.write_text(
                rm.read_text(encoding="utf-8").replace(
                    "### `draft`\n",
                    "### `draft`\n\n| Spec | Summary | Updated |\n|---|---|---|\n"
                    "| [`unmapped-spec.md`](unmapped-spec.md) | Synthetic unmapped spec for verifier test. | 2026-12-30 |\n",
                ),
                encoding="utf-8",
            )
            res = run_doctor(troot)
            self.assertNotEqual(res.returncode, 0)
            self.assertIn("feature-map-sync", res.stderr)
            self.assertIn("unmapped spec `specs/unmapped-spec.md`", res.stderr)

    def test_install_sh_hermetic(self) -> None:
        res = subprocess.run(
            ["bash", str(ROOT / "verifiers" / "test_install.sh")],
            text=True,
            capture_output=True,
            check=False,
        )
        self.assertEqual(res.returncode, 0, msg=f"stdout:\n{res.stdout}\nstderr:\n{res.stderr}")


if __name__ == "__main__":
    unittest.main(verbosity=2)
