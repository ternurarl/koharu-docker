#!/usr/bin/env python3
"""Unit tests for scripts/audit_koharu_memory.py.

Run with `python3 -m unittest scripts/test_audit_koharu_memory.py` on Linux; the
audit reads `/proc`, so every test is skipped on other platforms.
"""
from __future__ import annotations

import json
import os
import re
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path
from unittest import mock

if sys.platform != "linux":
    raise unittest.SkipTest("the audit script reads the Linux /proc filesystem")

SCRIPT = Path(__file__).resolve().parent / "audit_koharu_memory.py"
REPOSITORY_ROOT = SCRIPT.parent.parent
sys.path.insert(0, str(SCRIPT.parent))

import audit_koharu_memory as audit  # noqa: E402


class MappingPathTests(unittest.TestCase):
    def test_keeps_the_whole_path_of_a_deleted_memfd(self) -> None:
        line = "7f00-8f00 rw-s 00000000 00:01 1234 /memfd:torch arena (deleted)"

        self.assertEqual(audit.mapping_path(line), "/memfd:torch arena (deleted)")

    def test_reports_anonymous_mappings_without_a_path(self) -> None:
        line = "7f00-8f00 rw-p 00000000 00:00 0"

        self.assertEqual(audit.mapping_path(line), audit.ANONYMOUS_PATH)

    def test_counts_a_deleted_memfd_as_anonymous_memory(self) -> None:
        self.assertTrue(audit.is_anonymous("/memfd:torch arena (deleted)"))
        self.assertTrue(audit.is_anonymous("/memfd:torch-arena"))
        self.assertFalse(audit.is_anonymous("/usr/lib/libtorch.so.2"))


class CategoryTests(unittest.TestCase):
    def test_classifies_the_data_local_package_store(self) -> None:
        # The headless server's data directory is `~/.local/share/Koharu`, with
        # a capital K, while the path is compared lowercased.
        path = "/home/koharu/.local/share/Koharu/packages/hugging-face/models/models--mayocream--koharu-layout-highres/snapshots/68077eb/config.json"

        self.assertEqual(audit.category(path), "runtime_libraries")

    def test_classifies_the_cache_package_store(self) -> None:
        path = "/home/koharu/.cache/koharu/packages/torch/version.txt"

        self.assertEqual(audit.category(path), "runtime_libraries")

    def test_keeps_model_weights_ahead_of_the_package_directory(self) -> None:
        path = "/home/koharu/.local/share/Koharu/packages/hugging-face/models/models--mayocream--koharu-layout-highres/snapshots/68077eb/model.safetensors"

        self.assertEqual(audit.category(path), "model_weights")

    def test_classifies_a_project_image(self) -> None:
        self.assertEqual(audit.category("/projects/chapter/page-001.png"), "project_images")


class TargetTests(unittest.TestCase):
    def test_detection_target_matches_the_checkpoint_the_pipeline_loads(self) -> None:
        module = (
            REPOSITORY_ROOT
            / "crates"
            / "koharu-ml"
            / "src"
            / "koharu_layout_rfdetr_seg_2xl"
            / "mod.rs"
        )
        text = module.read_text(encoding="utf-8")
        repository, revision = re.search(
            r'model_repository!\("([^"]+)" @ "([^"]+)"', text
        ).groups()
        label, model_directory, pinned_revision, filename = audit.TARGETS[0]

        self.assertEqual(label, "detection")
        self.assertEqual(model_directory, "models--" + repository.replace("/", "--"))
        self.assertEqual(pinned_revision, revision)
        self.assertEqual(filename, "model.safetensors")


class StoreRootTests(unittest.TestCase):
    def test_finds_the_data_local_store_below_a_home_directory(self) -> None:
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            store = root / "home" / "koharu" / audit.STORE_SUFFIXES[0]
            store.mkdir(parents=True)

            self.assertEqual(audit.home_store_roots(root), [store])

    def test_model_files_uses_the_snapshot_layout(self) -> None:
        label, repository, revision, filename = audit.TARGETS[0]
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            weights = root / repository / "snapshots" / revision / filename
            weights.parent.mkdir(parents=True)
            weights.write_bytes(b"weights")

            with mock.patch.object(audit, "store_roots", return_value=[root, root]):
                found = audit.model_files(0)

        self.assertEqual(len(found), 1)
        self.assertEqual(found[0]["model"], label)
        self.assertEqual(found[0]["bytes"], len(b"weights"))


class CommandLineTests(unittest.TestCase):
    def run_audit(self, *arguments: str, cwd: str | None = None) -> subprocess.CompletedProcess:
        return subprocess.run(
            [sys.executable, str(SCRIPT), "--pid", str(os.getpid()), *arguments],
            cwd=cwd,
            capture_output=True,
            text=True,
            check=False,
        )

    def before_report(self, **overrides) -> dict:
        report = {
            "memory_current": 10**12,
            "memory_swap_current": 10**12,
            "swap_kib": 10**12,
            "status_kib": {"VmRSS": 10**12, "VmSwap": 10**12, "RssAnon": 10**12, "RssFile": 0, "RssShmem": 0},
            "anonymous_mappings_bytes": {"[heap]": 10**12, "/memfd:torch arena (deleted)": 10**12},
            "task_children": [],
            "open_model_files": [],
        }
        report.update(overrides)
        return report

    def test_writes_the_report_into_the_working_directory_by_default(self) -> None:
        with tempfile.TemporaryDirectory() as temporary:
            result = self.run_audit(cwd=temporary)
            produced = sorted(
                path.name for path in Path(temporary).glob("koharu-memory-audit-*")
            )
            written = (Path(temporary) / produced[0] / "report.json").is_file()

        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(len(produced), 1, result.stdout)
        self.assertTrue(written)

    def test_exits_zero_when_the_comparison_holds(self) -> None:
        with tempfile.TemporaryDirectory() as temporary:
            before = Path(temporary) / "before.json"
            before.write_text(json.dumps(self.before_report()), encoding="utf-8")
            result = self.run_audit(
                "--compare",
                str(before),
                "--output",
                str(Path(temporary) / "after"),
            )

        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn("all criteria held", result.stdout)

    def test_exits_non_zero_when_the_comparison_fails(self) -> None:
        with tempfile.TemporaryDirectory() as temporary:
            before = Path(temporary) / "before.json"
            before.write_text(
                json.dumps(self.before_report(anonymous_mappings_bytes={})),
                encoding="utf-8",
            )
            output = Path(temporary) / "after"
            result = self.run_audit("--compare", str(before), "--output", str(output))
            verdict = json.loads((output / "report.json").read_text(encoding="utf-8"))[
                "verdict"
            ]

        self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
        self.assertTrue(verdict, "the failing comparison reported no failure")
        self.assertIn("FAIL", result.stdout)


if __name__ == "__main__":
    unittest.main()
