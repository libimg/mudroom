#!/usr/bin/env python3
"""Deterministic regression & mutation self-tests for verifiers/doctor.sh."""

from __future__ import annotations

import json
import os
import pathlib
import shutil
import subprocess
import sys
import tempfile
import unittest

ROOT = pathlib.Path(__file__).resolve().parent.parent
DOCTOR = ROOT / "verifiers" / "doctor.sh"

sys.dont_write_bytecode = True
sys.path.insert(0, str(ROOT / "verifiers"))
import update_libimg_pins  # noqa: E402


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

    def test_update_libimg_workflow_yaml_and_shell_syntax(self) -> None:
        wf_path = ROOT / ".github" / "workflows" / "update-libimg.yml"
        self.assertTrue(wf_path.is_file(), "missing .github/workflows/update-libimg.yml")
        raw = wf_path.read_text(encoding="utf-8")
        try:
            import yaml  # type: ignore[import-not-found]

            doc = yaml.safe_load(raw)
        except ModuleNotFoundError:
            ruby_res = subprocess.run(
                [
                    "ruby",
                    "-ryaml",
                    "-rjson",
                    "-e",
                    "puts JSON.generate(YAML.safe_load(File.read(ARGV[0]), aliases: true))",
                    str(wf_path),
                ],
                text=True,
                capture_output=True,
                check=False,
            )
            self.assertEqual(ruby_res.returncode, 0, msg=ruby_res.stderr)
            doc = json.loads(ruby_res.stdout)

        self.assertIsInstance(doc, dict)
        # PyYAML parses unquoted `on:` as boolean True unless using YAML 1.2;
        # Ruby YAML->JSON emits string key "true". Handle all three cleanly.
        triggers = doc.get("on", doc.get(True, doc.get("true")))
        self.assertIsInstance(triggers, dict)
        self.assertIn("schedule", triggers)
        self.assertIn("workflow_dispatch", triggers)
        self.assertIn("repository_dispatch", triggers)
        self.assertEqual(triggers["repository_dispatch"].get("types"), ["libimg-updated"])
        dispatch_inputs = triggers["workflow_dispatch"].get("inputs", {})
        self.assertIn("rev", dispatch_inputs)
        self.assertIn("dry_run", dispatch_inputs)
        self.assertEqual(doc.get("permissions"), {"contents": "write"})
        self.assertNotIn("gh pr ", raw)
        self.assertNotIn("chore/auto-update-libimg", raw)

        steps = doc["jobs"]["update"]["steps"]
        checkout_step = next(s for s in steps if s.get("name") == "Checkout repository")
        self.assertEqual(
            checkout_step.get("with", {}).get("token"),
            "${{ secrets.AUTO_UPDATE_TOKEN || github.token }}",
        )
        push_step = next(s for s in steps if s.get("name") == "Push update to main")
        push_run = push_step["run"]
        self.assertIn("git push origin HEAD:main", push_run)
        self.assertIn("git fetch origin main", push_run)
        self.assertIn("git rebase origin/main", push_run)
        self.assertIn("AUTO_UPDATE_TOKEN", push_run)
        self.assertIn("GITHUB_TOKEN", push_run)
        self.assertIn("GITHUB_STEP_SUMMARY", push_run)
        for step in steps:
            run_script = step.get("run")
            if not run_script:
                continue
            self.assertNotIn(
                "${{",
                run_script,
                msg=f"step {step.get('name')!r} must pass expressions via env:, not inline ${{ ... }}",
            )
            bash_res = subprocess.run(
                ["bash", "-n"],
                input=run_script,
                text=True,
                capture_output=True,
                check=False,
            )
            self.assertEqual(
                bash_res.returncode,
                0,
                msg=f"bash -n failed for step {step.get('name')!r}: {bash_res.stderr}",
            )

    def test_update_libimg_pins_idempotent_and_consistent(self) -> None:
        real_pins = update_libimg_pins.read_pins(ROOT)
        self.assertGreaterEqual(len(real_pins), 7)
        self.assertEqual(len({p.rev for p in real_pins}), 1)

        with tempfile.TemporaryDirectory(prefix="mudroom_libimg_pins_") as tmp:
            troot = pathlib.Path(tmp)
            (troot / "fuzz").mkdir()
            shutil.copy2(ROOT / "Cargo.toml", troot / "Cargo.toml")
            shutil.copy2(ROOT / "fuzz" / "Cargo.toml", troot / "fuzz" / "Cargo.toml")

            target_sha = "0123456789abcdef0123456789abcdef01234567"
            dry = update_libimg_pins.update_pins(troot, target_sha, dry_run=True)
            self.assertTrue(dry["changed"])
            self.assertEqual(
                (troot / "Cargo.toml").read_text(encoding="utf-8"),
                (ROOT / "Cargo.toml").read_text(encoding="utf-8"),
            )

            first = update_libimg_pins.update_pins(troot, target_sha)
            self.assertTrue(first["changed"])
            updated_root = (troot / "Cargo.toml").read_text(encoding="utf-8")
            updated_fuzz = (troot / "fuzz" / "Cargo.toml").read_text(encoding="utf-8")
            self.assertEqual({p.rev for p in update_libimg_pins.read_pins(troot)}, {target_sha})

            second = update_libimg_pins.update_pins(troot, target_sha)
            self.assertFalse(second["changed"])
            self.assertEqual((troot / "Cargo.toml").read_text(encoding="utf-8"), updated_root)
            self.assertEqual((troot / "fuzz" / "Cargo.toml").read_text(encoding="utf-8"), updated_fuzz)

            with self.assertRaises(ValueError):
                update_libimg_pins.update_pins(troot, "not-a-sha")

            # Partial mismatch must fail --check-current
            (troot / "fuzz" / "Cargo.toml").write_text(
                updated_fuzz.replace(target_sha, "fedcba9876543210fedcba9876543210fedcba98"),
                encoding="utf-8",
            )
            chk = subprocess.run(
                [sys.executable, str(ROOT / "verifiers" / "update_libimg_pins.py"), "--root", str(troot), "--check-current"],
                text=True,
                capture_output=True,
                check=False,
            )
            self.assertNotEqual(chk.returncode, 0)
            self.assertIn("inconsistent libimg revs", chk.stderr)

    def test_map_verifier_syntax_and_extract(self) -> None:
        map_sh = ROOT / "verifiers" / "map.sh"
        self.assertTrue(map_sh.is_file())
        syntax = subprocess.run(
            ["bash", "-n", str(map_sh)],
            text=True,
            capture_output=True,
            check=False,
        )
        self.assertEqual(syntax.returncode, 0, msg=syntax.stderr)
        with tempfile.TemporaryDirectory(prefix="mudroom_map_stub_") as tmp:
            stub = pathlib.Path(tmp) / "mud"
            stub.write_text("#!/usr/bin/env bash\nprintf '%s\\n' \"$*\"\n", encoding="utf-8")
            stub.chmod(0o755)
            env = os.environ.copy()
            env.pop("MUD_BIN", None)
            env["MUD_TEST_BIN"] = str(stub)
            res = subprocess.run(
                ["bash", str(map_sh), "coverage", "--holes", "--json"],
                cwd=str(ROOT),
                env=env,
                text=True,
                capture_output=True,
                check=False,
            )
            self.assertEqual(res.returncode, 0, msg=res.stderr)
            self.assertEqual(
                res.stdout.strip(),
                f"map --repo {ROOT} coverage --holes --json",
            )


if __name__ == "__main__":
    unittest.main(verbosity=2)
