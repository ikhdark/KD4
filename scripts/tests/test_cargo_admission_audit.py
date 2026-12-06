"""Disposable Windows checks for lane custody and build-resource admission."""

from contextlib import ExitStack, redirect_stderr
import io
import json
import os
from pathlib import Path
import sys
import tempfile
import unittest
from unittest import mock

from scripts.build import cargo_resources as resource
from scripts.build import rust_build_status as lane
from scripts.common import process_owner

MIB = 1024 * 1024


@unittest.skipUnless(os.name == "nt", "exercises native Windows file locks and Job Objects")
class AdmissionAuditTests(unittest.TestCase):
    def setUp(self):
        self.stack = ExitStack()
        self.addCleanup(self.stack.close)
        self.root = Path(self.stack.enter_context(tempfile.TemporaryDirectory(prefix="cargo-admit-")))
        self.pool = self.root / "pool"
        self.env = {key: value for key, value in os.environ.items()
                    if not key.startswith(resource.PREFIX) and key != "CARGO_BUILD_JOBS"}
        self.env.update({resource.PREFIX + key: value for key, value in {
            "RESOURCE_ROOT": str(self.pool), "MAX_ACTIVE": "4", "CPU_PERCENT": "80",
            "PHYSICAL_RESERVE_MIB": "1", "COMMIT_RESERVE_MIB": "1", "WARM_BASE_MIB": "1",
            "COLD_BASE_MIB": "1", "MEMORY_PER_JOB_MIB": "1",
        }.items()})
        self.stack.enter_context(redirect_stderr(io.StringIO()))

    def lease(self, command=None, **settings):
        env = {**self.env, **{resource.PREFIX + key: value for key, value in settings.items()}}
        result = resource.BuildLease(env, False, {"command": command or [sys.executable, "-c", "pass"]})
        self.addCleanup(result.finish)
        return result

    def owned_fixture(self, lease):
        # Parent owns the job; blocked fixture child cannot touch any existing data.
        return process_owner.owned_process([sys.executable, "-c", "import time; time.sleep(30)"],
                                         job_name=lease.job_name, on_job_ready=lease.ready,
                                         on_job_stopped=lease.stopped)

    def test_ready_stable_overlap_and_release_use_native_hard_caps(self):
        first, second = self.lease(), self.lease()
        self.assertTrue(first.acquire(wait=False))
        with self.owned_fixture(first):
            self.assertEqual(first.api.cpu_rate(first.job.handle), 8000)
            self.assertTrue(second.acquire(wait=False))
            with ExitStack() as second_job:
                second_job.enter_context(self.owned_fixture(second))
                self.assertEqual(first.api.cpu_rate(first.job.handle), 4000)
                self.assertEqual(second.api.cpu_rate(second.job.handle), 4000)
                first.last_poll = float("-inf")
                with mock.patch.object(first.api, "set_cpu", wraps=first.api.set_cpu) as setter, \
                     mock.patch.object(first.api, "job", wraps=first.api.job) as opened:
                    first.poll()
                    setter.assert_not_called()
                    opened.assert_not_called()
                self.assertEqual(first.rows[-1]["activeBuilds"], 2)
                self.assertEqual(first.rows[-1]["cpuRate"], 4000)
                # This timed-out sample attempts one exclusive open; it cannot
                # wait for the monitor's own fixture holder to release later.
                holder = first.api.exclusive(self.pool / "coordination.lock")
                self.assertIsNotNone(holder)
                try:
                    first.last_poll = float("-inf")
                    with mock.patch.object(first.api, "exclusive", wraps=first.api.exclusive) as attempts:
                        first.poll()
                        self.assertEqual(attempts.call_count, 1)
                    self.assertEqual(first.record["coordinationSkips"], 1)
                finally:
                    first.api.api.CloseHandle(holder)
                with mock.patch.object(second.job, "build_resource_receipt",
                                       wraps=second.job.build_resource_receipt) as terminal:
                    second_job.close()
                    self.assertEqual(terminal.call_count, 1)
            self.assertEqual(second.rows[-1]["job"], second.record["terminal"])
            self.assertEqual(second.rows[-1]["job"]["activeProcesses"], 0)
            second.finish()
            self.assertEqual(first.api.cpu_rate(first.job.handle), 8000)

    def test_ready_contention_prevents_child_resume(self):
        lease = self.lease()
        self.assertTrue(lease.acquire(wait=False))
        holder = lease.api.exclusive(self.pool / "coordination.lock")
        self.assertIsNotNone(holder)
        marker = self.root / "child-ran"
        coordination = lease.api.coordination
        try:
            with mock.patch.object(lease.api, "coordination",
                                   side_effect=lambda root, **kw: coordination(root, timeout=0)):
                with self.assertRaises(resource.ResourceCoordinationTimeout):
                    with process_owner.owned_process([
                        sys.executable, "-c",
                        "from pathlib import Path; import sys; Path(sys.argv[1]).touch()", str(marker),
                    ], job_name=lease.job_name, on_job_ready=lease.ready,
                            on_job_stopped=lease.stopped):
                        self.fail("uncapped child passed readiness")
        finally:
            lease.api.api.CloseHandle(holder)
        self.assertFalse(marker.exists())

    def test_cached_membership_detects_atomic_quarantine_and_reclaims_dead_owner(self):
        a, b = self.lease(), self.lease()
        self.assertTrue(a.acquire(wait=False))
        self.assertTrue(b.acquire(wait=False))
        cache = {}
        rows, reclaimed = resource._active(a.api, self.pool, cache=cache)
        self.assertEqual((len(rows), reclaimed, len(cache)), (2, False, 2))
        with mock.patch.object(resource.json, "loads", wraps=resource.json.loads) as parsed:
            resource._active(a.api, self.pool, cache=cache)
            parsed.assert_not_called()
        # Simulate loss of our own disposable owner's lock while its tree is
        # alive; stale reclamation must keep it until the job actually stops.
        with process_owner.owned_process([sys.executable, "-c", "import time; time.sleep(30)"],
                                         job_name=b.job_name, on_job_ready=b.ready):
            b.api.api.CloseHandle(b.handle)
            b.handle = None
            rows, reclaimed = resource._active(a.api, self.pool, cache=cache)
            self.assertEqual((len(rows), reclaimed), (2, False))
        rows, reclaimed = resource._active(a.api, self.pool, cache=cache)
        self.assertEqual((len(rows), reclaimed), (1, True))
        self.assertFalse(b.path.exists())
        self.assertEqual(set(cache), {a.path})
        # Atomic replacement makes the quarantine visible even if mtime repeats.
        before = a.path.stat().st_mtime_ns
        resource.write_json_atomic(a.path, {**a.row, "quarantined": True})
        os.utime(a.path, ns=(before, before))
        with self.assertRaises(process_owner.CleanupFailed):
            resource._active(a.api, self.pool, cache=cache)

    def test_waiter_cap_and_impossible_fit_preserve_order(self):
        # The pool owns parallelism, so a command-line -j is not a cap; the env value is.
        self.assertEqual(resource.budget_command(["cargo", "check", "-j1"], 8, {})[1], 8)
        self.assertEqual(resource.budget_command(["cargo", "check"], 8, {"CARGO_BUILD_JOBS": "2"})[1], 8)
        cap = resource.BuildLease({**self.env, resource.PREFIX + "MAX_JOBS": "1"}, False, {"command": ["cargo", "check"]})
        self.addCleanup(cap.finish)
        cap.waiter_path = self.pool / "waiters" / ("0" * 20 + "-" + cap.token + ".json")
        cap._enqueue()
        self.assertEqual(json.loads(cap.waiter_path.read_text("utf-8"))["jobLimit"], 1)
        current = self.lease()
        memory = {"availablePhysicalBytes": 5 * MIB, "commitLimitBytes": 5 * MIB, "commitBytes": 0}
        with mock.patch.object(current.api, "snapshot", return_value=memory), \
             mock.patch.object(resource.os, "cpu_count", return_value=8):
            self.assertTrue(current.acquire(wait=False))
        self.assertEqual(current.row["jobs"], 1)
        self.assertTrue(cap.waiter_path.exists())

        blocked = self.lease(MAX_ACTIVE="1")
        with mock.patch.object(resource, "_waiter", wraps=resource._waiter) as decode:
            self.assertFalse(blocked.acquire(wait=False))
            self.assertFalse(blocked.acquire(wait=False))
            decode.assert_not_called()
        self.assertIn("active_build_limit", blocked.record["waitReasons"])
        self.assertTrue(blocked.waiter_path.exists())

    def test_resource_wait_notices_release_without_waiting_full_fallback(self):
        holder, waiter = self.lease(MAX_ACTIVE="1"), self.lease(MAX_ACTIVE="1")
        self.assertTrue(holder.acquire(wait=False))
        self.assertFalse(waiter.acquire(wait=False))
        self.assertEqual(waiter.retry_blockers, (holder.path,))
        pauses = []

        def release(delay):
            pauses.append(delay)
            holder.release()

        with mock.patch.object(resource.time, "sleep", side_effect=release):
            waiter.wait_for_retry()
        self.assertEqual(pauses, [0.02])
        self.assertTrue(waiter.acquire(wait=False))

    def test_sample_rollover_keeps_population_and_omitted_peak(self):
        with mock.patch.object(resource.BuildLease, "RETAINED_SAMPLES", 2):
            lease = self.lease()
        self.assertTrue(lease.acquire(wait=False))
        system = lease.api.snapshot()
        peak = system["commitBytes"] + MIB
        low = system["availablePhysicalBytes"] - MIB
        injected = {**system, "commitBytes": peak, "availablePhysicalBytes": low}
        snapshots = [system, injected, system, system, system, system]
        with mock.patch.object(lease.api, "snapshot", side_effect=snapshots):
            with self.owned_fixture(lease):
                for _ in range(4):
                    lease.last_poll = float("-inf")
                    lease.poll()
        lease.finish()
        record = json.loads(lease.receipt_path.read_text("utf-8"))
        self.assertEqual((record["sampleCount"], record["samplesOmitted"], len(record["samples"])), (6, 3, 3))
        self.assertEqual(record["sampledPeakSystemCommitBytes"], peak)
        self.assertEqual(record["sampledMinimumAvailablePhysicalBytes"], low)
        self.assertEqual(record["samples"][-1]["job"], record["terminal"])

    def test_receipt_publication_failure_retains_actual_exit_and_custody(self):
        original = resource.write_json_atomic

        def fail_receipt(path, data, **kwargs):
            if path.parent.name == "receipts":
                raise PermissionError("disposable receipt publication fault")
            return original(path, data, **kwargs)

        for code in (0, 7):
            record = {}
            with mock.patch.object(resource, "write_json_atomic", side_effect=fail_receipt), \
                 mock.patch.object(resource, "budget_command", wraps=resource.budget_command) as budget:
                result = resource.run_build([sys.executable, "-c", f"raise SystemExit({code})"],
                                            resource_record=record, check=False, env=self.env)
            self.assertEqual(budget.call_count, 1)
            self.assertEqual(result.returncode, code)
            self.assertEqual(record["exitCode"], code)
            self.assertEqual(record["receiptStatus"], "failed")
            self.assertIn("disposable receipt", record["receiptError"])
            self.assertFalse(Path(record["receiptPath"]).exists())
            self.assertFalse(list(self.pool.glob("*.json")))

    def test_receipt_failure_does_not_mask_cleanup_failure(self):
        original = resource.write_json_atomic
        cleanup = process_owner.CleanupFailed("disposable cleanup fault")

        def fail_receipt(path, data, **kwargs):
            if path.parent.name == "receipts":
                raise PermissionError("disposable receipt fault")
            return original(path, data, **kwargs)

        record = {}
        with mock.patch.object(resource, "run_owned", side_effect=cleanup), \
             mock.patch.object(resource, "write_json_atomic", side_effect=fail_receipt):
            with self.assertRaises(process_owner.CleanupFailed) as raised:
                resource.run_build([sys.executable, "-c", "pass"], resource_record=record, env=self.env)
        self.assertIs(raised.exception, cleanup)
        self.assertEqual(record["receiptStatus"], "failed")
        lease_file = self.pool / Path(record["receiptPath"]).name
        self.assertTrue(json.loads(lease_file.read_text("utf-8"))["quarantined"])

    def test_lane_probes_only_viable_paths_and_retains_native_cargo_checks(self):
        repo, lanes = self.root / "repo", self.root / "lanes"
        repo.mkdir()
        lane.initialize_cargo_lanes_root(repo, lanes)
        family = lane.source_lane_name("audit", lane.source_root_identity(repo))
        managed, native = lanes / family, lanes / (family + "-2")
        for home in (managed, native):
            for directory in (".fingerprint", "deps", "build"):
                (home / "debug" / directory).mkdir(parents=True)
        with ExitStack() as locks:
            for path in (managed / ".lane-active.lock", native / ".cargo-lock"):
                held = lane._try_acquire_binary_file_lock(path)
                self.assertIsNotNone(held)
                locks.callback(held.close)
                locks.callback(lane._release_binary_file_lock, held)
            with mock.patch.object(lane, "cargo_lock_is_busy", wraps=lane.cargo_lock_is_busy) as cargo, \
                 mock.patch.object(lane, "_is_warm_lane_dir", wraps=lane._is_warm_lane_dir) as warm:
                with lane.reserve_cargo_lane(repo_root=repo, requested_lane="audit", command=[],
                                             lane_root=lanes, allow_cold_overflow=True) as (name, target):
                    self.assertEqual((name, target), (family + "-3", lanes / (family + "-3")))
                self.assertCountEqual([row.args[0] for row in warm.call_args_list], [managed, native])
                self.assertEqual([row.args[0] for row in cargo.call_args_list], [native, lanes / (family + "-3")])
                # Rejected external Cargo target released its managed lock.
                returned = lane._try_acquire_binary_file_lock(native / ".lane-active.lock")
                self.assertIsNotNone(returned)
                with returned:
                    lane._release_binary_file_lock(returned)

    def test_resource_retry_releases_lane_and_uses_admission_cadence(self):
        repo, lanes = self.root / "repo", self.root / "lanes"
        repo.mkdir()
        delays, attempts = [], []

        def admit(path):
            attempts.append(path)
            return len(attempts) == 3

        def while_sleeping(delay):
            delays.append(delay)
            held = lane._try_acquire_binary_file_lock(attempts[-1] / ".lane-active.lock")
            self.assertIsNotNone(held)
            with held:
                lane._release_binary_file_lock(held)

        with mock.patch.object(lane.time, "sleep", side_effect=while_sleeping):
            with lane.reserve_cargo_lane(repo_root=repo, requested_lane="audit", command=[],
                                         lane_root=lanes, admit=admit):
                pass
        self.assertEqual(delays, [0.25, 0.25])
        self.assertEqual(len(set(attempts)), 1)

    def test_worktree_joins_its_owner_and_fallback_policy_equals_the_shared_file(self):
        owner, worktree = self.root / "owner/kd4", self.root / "worktrees/audit/kd4"
        linked = owner / ".git/worktrees/audit"
        linked.mkdir(parents=True)
        worktree.mkdir(parents=True)
        (linked / "commondir").write_text("../..\n", encoding="utf-8")
        (worktree / ".git").write_text(f"gitdir: {linked.as_posix()}\n", encoding="utf-8")
        self.assertEqual(resource._main_checkout(worktree), owner)
        self.assertEqual(resource._main_checkout(owner), owner)
        # One build under a tighter fallback would queue every other build with it.
        env = {key: value for key, value in self.env.items() if not key.startswith(resource.PREFIX)}
        shared = resource.policy(env)
        with mock.patch.object(resource, "shared_defaults", return_value={}):
            self.assertEqual(resource.policy(env), shared)


if __name__ == "__main__":
    unittest.main()
