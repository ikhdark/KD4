"""Windows regression checks for scheduled lane maintenance and lane reports."""

from __future__ import annotations

import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import time
import unittest
from unittest.mock import patch

from scripts.build import rust_build_status as builds

ROOT = Path(__file__).resolve().parents[2]
POWERSHELL = shutil.which("powershell")


@unittest.skipUnless(os.name == "nt", "Windows build workflow")
class MaintenanceTests(unittest.TestCase):
    def setUp(self) -> None:
        temporary = tempfile.TemporaryDirectory(prefix="kd4 maintenance test ")
        self.addCleanup(temporary.cleanup)
        self.root = Path(temporary.name)
        self.lanes = self.root / "lanes with spaces"
        self.lanes.mkdir()
        (self.lanes / builds.CARGO_LANES_ROOT_MARKER).write_text(
            builds.CARGO_LANES_ROOT_MARKER_CONTENT, encoding="utf-8"
        )

    def test_launch_filter_uses_cooldown_and_exact_names(self) -> None:
        stamp = self.lanes / ".gc-stamp"
        stamp.touch()
        lookalike = self.lanes / "not-a-lane.trash-1234"
        lookalike.mkdir()
        lock = self.lanes / ".cargo-lane-trash-cleanup.lock"
        with (
            patch.dict(os.environ, {
                "CODEX_CARGO_LANE_DISABLE_BACKGROUND_DELETE": "0",
                "CODEX_CARGO_LANE_GC_INTERVAL_HOURS": "1",
            }),
            patch.object(builds, "_maintenance_launch_lease", return_value=None) as claim,
        ):
            builds.request_cargo_lane_maintenance(ROOT, self.lanes)
            claim.assert_not_called()
            (self.lanes / "lane.trash-20260101000000000").mkdir()
            lock.touch()
            builds.request_cargo_lane_maintenance(ROOT, self.lanes)
            claim.assert_not_called()
            old = time.time() - 65
            os.utime(lock, (old, old))
            builds.request_cargo_lane_maintenance(ROOT, self.lanes)
            claim.assert_called_once_with(self.lanes)
            # A due prune must not inherit the trash-only cooldown.
            lock.touch()
            stamp.unlink()
            builds.request_cargo_lane_maintenance(ROOT, self.lanes)
            self.assertEqual(claim.call_count, 2)

    def test_report_shares_warm_protection_without_changing_selection(self) -> None:
        with patch.dict(os.environ, {"CODEX_CARGO_LANES_ROOT": str(self.lanes)}):
            for name in ("check", "check-2", "check-20260101000000"):
                lane = self.lanes / name
                (lane / "debug" / ".fingerprint").mkdir(parents=True)
                (lane / "debug" / "deps").mkdir()
                (lane / "debug" / "build").mkdir()
            with patch.object(builds, "protected_warm_lanes",
                              wraps=builds.protected_warm_lanes) as protect:
                lines = builds.lane_report_lines(repo_root=self.root, processes=[])
            self.assertTrue(any(line.startswith("warm-protected:") for line in lines), lines)
            self.assertIn("  check-20260101000000", lines)
            protect.assert_called_once()
            self.assertEqual(builds.lane_last_used_mtime(self.lanes / "check"),
                             (self.lanes / "check" / "debug").stat().st_mtime)

    @unittest.skipUnless(POWERSHELL, "Windows PowerShell is required")
    def test_worker_prunes_when_proven_and_still_cleans_trash_after_refusal(self) -> None:
        for subdir in ("build", "common"):
            shutil.copytree(ROOT / "scripts" / subdir, self.root / "scripts" / subdir,
                            ignore=shutil.ignore_patterns("__pycache__"))
        tools = self.root / "scripts" / "build"
        owner = tools / "rust_build_status.py"
        # Only the disposable owner uses a controlled process inventory.  All
        # PowerShell ownership, Python admission, file operations, and receipts
        # below remain on their actual code paths.
        source = owner.read_text(encoding="utf-8")
        anchor = 'if __name__ == "__main__":'
        self.assertEqual(source.count(anchor), 1)
        owner.write_text(source.replace(anchor, """
def active_rust_processes():
    if os.environ.get("KD4_FIXTURE_SCAN_REFUSAL") == "1":
        raise RustProcessScanError("injected inventory refusal")
    return []

""" + anchor), encoding="utf-8")
        env = os.environ.copy()
        for key in ("CODEX_CARGO_LANES_ROOT", "CODEX_CARGO_LANE_ACTIVE_NAMES",
                    "CODEX_CARGO_LANE_MAX_LANE_BYTES", "CODEX_CARGO_LANE_MAX_TOTAL_BYTES",
                    "CODEX_CARGO_TARGET_MAX_TOTAL_BYTES"):
            env.pop(key, None)
        env["PATH"] = str(Path(sys.executable).parent) + os.pathsep + env["PATH"]
        raw = self.root / "codex-rs" / "target" / "foreign" / "debug" / "build"
        raw.mkdir(parents=True)
        for fail in (True, False):
            with self.subTest(scan_refusal=fail):
                env["KD4_FIXTURE_SCAN_REFUSAL"] = str(int(fail))
                env["CODEX_CARGO_LANE_GC_INTERVAL_HOURS"] = "0"
                (self.lanes / ".gc-retry").unlink(missing_ok=True)
                stale = self.lanes / "check-20260101000000"
                (stale / "profile").mkdir(parents=True, exist_ok=True)
                trash = self.lanes / "check.trash-20260101000000000"
                trash.mkdir()
                protected = self.lanes / "evidence.trash-20260101000000000" / "test-runner-logs"
                if fail:
                    protected.mkdir(parents=True)
                else:
                    # A detached tree containing published evidence intentionally
                    # prevents a clean GC receipt. Keep it as a fixture outside
                    # the recovery scan when verifying the successful path.
                    retained = self.root / "retained-evidence"
                    protected.parent.rename(retained)
                    protected = retained / "test-runner-logs"
                result = subprocess.run(
                    [POWERSHELL, "-NoProfile", "-NonInteractive", "-File",
                     str(tools / "cargo-lane-trash-cleanup.ps1"), "-LanesRoot",
                     str(self.lanes), "-Prune", "-RetryDelaySeconds", "0"],
                    cwd=self.root, env=env, capture_output=True, timeout=30,
                )
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertEqual(stale.exists(), fail)
                self.assertFalse(trash.exists())
                self.assertTrue(protected.is_dir() and raw.is_dir())
                log = self.lanes / ".trash-cleanup.log"
                diagnostic = log.read_bytes() if log.is_file() else b""
                self.assertEqual((self.lanes / ".gc-stamp").is_file(), not fail, diagnostic)
                self.assertEqual((self.lanes / ".gc-retry").is_file(), fail, diagnostic)
