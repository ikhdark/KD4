"""Windows managed-build admission. Lane custody remains with the lane owner.

Cargo jobs are selected once. Named owning jobs enforce a shared, adaptive CPU
ceiling for whole trees; physical/commit admission is predictive, not an OOM
guarantee. No daemon, priority changes, machine setup, or hard memory limits.
Refused requests that fit are admitted in arrival order (see _waiters).
"""
from __future__ import annotations

import contextlib
import ctypes
from ctypes import wintypes as w
import json
import os
from pathlib import Path
import re
import sys
import time
import uuid

from scripts.common.atomic_json import write_json_atomic
from scripts.common.process_owner import CleanupFailed, check_operation, run_owned

GIB = 1024 ** 3
PREFIX = "CODEX_CARGO_BUILD_"


def _integer(env, name, default, minimum=1, maximum=None):
    value = int(env.get(PREFIX + name, str(default)))
    if value < minimum or (maximum is not None and value > maximum):
        raise ValueError(f"{PREFIX + name} is outside its supported range")
    return value


def resource_root(env):
    owner = Path(__file__).resolve().parents[2]
    if PREFIX + "RESOURCE_ROOT" in env:
        return Path(env[PREFIX + "RESOURCE_ROOT"]).absolute()
    if (owner.parent.name == "workspaces" and owner.parent.parent.name == ".builds"
            and owner.parent.parent.parent.name.casefold() == "kdr"):
        # KDR-managed snapshots must share the main resource pool.
        kdr = owner.parent.parent.parent
    else:
        kdr = owner if owner.name.lower() == "kdr" else owner.parent / "KDR"
    legacy = kdr / ".local/benchmarks/builds"
    if legacy.exists():
        raise ValueError(f"managed build storage must be moved from {legacy} to {kdr / '.builds'}; refusing a second resource pool")
    return (kdr / ".builds/resources").absolute()


def policy(env):
    max_active = _integer(env, "MAX_ACTIVE", 6)
    return {
        "maxActive": max_active,
        "maxCold": _integer(env, "MAX_COLD", max_active),
        "cpuPercent": _integer(env, "CPU_PERCENT", 100, maximum=100),
        "memoryPerJobBytes": _integer(env, "MEMORY_PER_JOB_MIB", 512) * 1024 ** 2,
        "coldBaseBytes": _integer(env, "COLD_BASE_MIB", 4096) * 1024 ** 2,
        "warmBaseBytes": _integer(env, "WARM_BASE_MIB", 2048) * 1024 ** 2,
        "physicalReserveBytes": _integer(env, "PHYSICAL_RESERVE_MIB", 2048) * 1024 ** 2,
        "commitReserveBytes": _integer(env, "COMMIT_RESERVE_MIB", 2048) * 1024 ** 2,
    }


class ResourceCoordinationTimeout(TimeoutError):
    """Another process kept coordination.lock past one 10s acquisition grace."""


def host_logical_processor_count(kernel32=None) -> int | None:
    """Native host topology, independent of Python's worker-count settings."""
    if os.name == "nt":
        api = kernel32 or ctypes.WinDLL("kernel32", use_last_error=True)
        query = api.GetActiveProcessorCount
        query.argtypes, query.restype = [w.WORD], w.DWORD
        return query(0xffff) or None  # ALL_PROCESSOR_GROUPS
    try:
        count = os.sysconf("SC_NPROCESSORS_ONLN")
    except (AttributeError, OSError, ValueError):
        return None
    return count if count > 0 else None


class WindowsResources:
    def __init__(self):
        if os.name != "nt":
            raise ValueError("managed resource admission requires Windows")
        self.api = ctypes.WinDLL("kernel32", use_last_error=True)
        signatures = {
            "CreateFileW": ([w.LPCWSTR, w.DWORD, w.DWORD, w.LPVOID, w.DWORD, w.DWORD, w.HANDLE], w.HANDLE),
            "CloseHandle": ([w.HANDLE], w.BOOL),
            "OpenJobObjectW": ([w.DWORD, w.BOOL, w.LPCWSTR], w.HANDLE),
            "QueryInformationJobObject": ([w.HANDLE, ctypes.c_int, w.LPVOID, w.DWORD, w.LPVOID], w.BOOL),
            "SetInformationJobObject": ([w.HANDLE, ctypes.c_int, w.LPVOID, w.DWORD], w.BOOL),
            "IsProcessInJob": ([w.HANDLE, w.HANDLE, ctypes.POINTER(w.BOOL)], w.BOOL),
            "GetCurrentProcess": ([], w.HANDLE),
            "GetSystemTimes": ([ctypes.POINTER(w.FILETIME)] * 3, w.BOOL),
            "GetActiveProcessorCount": ([w.WORD], w.DWORD),
            "GetActiveProcessorGroupCount": ([], w.WORD),
        }
        for name, (args, result) in signatures.items():
            function = getattr(self.api, name)
            function.argtypes, function.restype = args, result
        self.host_processor_count = host_logical_processor_count(self.api)
        self.processor_groups = self.api.GetActiveProcessorGroupCount()

    def exclusive(self, path):
        handle = self.api.CreateFileW(str(path), 0xC0000000, 0, None, 4, 0x80, None)
        if handle == ctypes.c_void_p(-1).value:
            error = ctypes.get_last_error()
            if error in (32, 33):
                return None
            raise ctypes.WinError(error)
        return handle

    @contextlib.contextmanager
    def coordination(self, root, *, cancellable=True):
        deadline = time.monotonic() + 10
        handle = None
        while handle is None:
            if cancellable:
                check_operation()
            handle = self.exclusive(root / "coordination.lock")
            if handle is None:
                if time.monotonic() >= deadline:
                    raise ResourceCoordinationTimeout("build resource coordination lock did not become free")
                time.sleep(0.02)
        try:
            yield
        finally:
            self.api.CloseHandle(handle)

    @contextlib.contextmanager
    def job(self, name):
        handle = self.api.OpenJobObjectW(6, False, name)  # QUERY | SET_ATTRIBUTES
        if not handle and ctypes.get_last_error() != 2:
            raise ctypes.WinError(ctypes.get_last_error())
        try:
            yield handle or None
        finally:
            if handle:
                self.api.CloseHandle(handle)

    def job_memory(self, handle):
        value = (ctypes.c_uint64 * 2)()
        if not self.api.QueryInformationJobObject(handle, 28, ctypes.byref(value), ctypes.sizeof(value), None):
            raise ctypes.WinError(ctypes.get_last_error())
        return value[0]

    def job_active(self, handle):
        value = ctypes.create_string_buffer(48)
        if not self.api.QueryInformationJobObject(handle, 1, value, 48, None):
            raise ctypes.WinError(ctypes.get_last_error())
        return int.from_bytes(value.raw[40:44], "little")

    def set_cpu(self, handle, rate):
        value = (w.DWORD * 2)(5, rate)  # ENABLE | HARD_CAP; 1..10000
        if not self.api.SetInformationJobObject(handle, 15, ctypes.byref(value), ctypes.sizeof(value)):
            raise ctypes.WinError(ctypes.get_last_error())

    def cpu_rate(self, handle):
        value = (w.DWORD * 2)()
        if not self.api.QueryInformationJobObject(handle, 15, ctypes.byref(value), ctypes.sizeof(value), None):
            raise ctypes.WinError(ctypes.get_last_error())
        return value[1]

    def snapshot(self):
        class Performance(ctypes.Structure):
            _fields_ = [("cb", w.DWORD)] + [(name, ctypes.c_size_t) for name in (
                "commit", "limit", "peak", "physical", "available", "cache",
                "kernel", "paged", "nonpaged", "page",
            )] + [(name, w.DWORD) for name in ("handles", "processes", "threads")]
        info = Performance()
        info.cb = ctypes.sizeof(info)
        query = ctypes.WinDLL("psapi", use_last_error=True).GetPerformanceInfo
        query.argtypes, query.restype = [ctypes.POINTER(Performance), w.DWORD], w.BOOL
        if not query(ctypes.byref(info), info.cb):
            raise ctypes.WinError(ctypes.get_last_error())
        snapshot = {
            "commitBytes": info.commit * info.page, "commitLimitBytes": info.limit * info.page,
            "physicalBytes": info.physical * info.page, "availablePhysicalBytes": info.available * info.page,
            "systemCpuIdle100ns": None, "systemCpuTotal100ns": None,
        }
        # On multi-group systems these counters are not host-wide.
        if self.processor_groups == 1:
            times = [w.FILETIME() for _ in range(3)]
            if self.api.GetSystemTimes(*(ctypes.byref(value) for value in times)):
                idle, kernel, user = [(value.dwHighDateTime << 32) | value.dwLowDateTime for value in times]
                snapshot.update(systemCpuIdle100ns=idle, systemCpuTotal100ns=kernel + user)
            else:
                snapshot["systemCpuError"] = str(ctypes.WinError(ctypes.get_last_error()))
        return snapshot


class PdhCounters:
    """English PDH names work on localized Windows; failure is explicit telemetry."""
    def __init__(self, paths):
        self.api = ctypes.WinDLL("pdh")
        self.handle = w.HANDLE()
        self.counters = {}
        self.error = None
        signatures = {
            "PdhOpenQueryW": ([w.LPCWSTR, ctypes.c_size_t, ctypes.POINTER(w.HANDLE)], w.LONG),
            "PdhAddEnglishCounterW": ([w.HANDLE, w.LPCWSTR, ctypes.c_size_t, ctypes.POINTER(w.HANDLE)], w.LONG),
            "PdhCollectQueryData": ([w.HANDLE], w.LONG),
            "PdhGetFormattedCounterValue": ([w.HANDLE, w.DWORD, w.LPVOID, w.LPVOID], w.LONG),
            "PdhCloseQuery": ([w.HANDLE], w.LONG),
        }
        for name, (args, result) in signatures.items():
            function = getattr(self.api, name)
            function.argtypes, function.restype = args, result
        try:
            self._ok(self.api.PdhOpenQueryW(None, 0, ctypes.byref(self.handle)))
            for name, path in paths:
                counter = w.HANDLE()
                self._ok(self.api.PdhAddEnglishCounterW(self.handle, path, 0, ctypes.byref(counter)))
                self.counters[name] = counter
            self._ok(self.api.PdhCollectQueryData(self.handle))
        except OSError as error:
            self.error = str(error)
            self.close()

    @staticmethod
    def _ok(code):
        if code:
            raise OSError(f"PDH status 0x{code & 0xffffffff:08x}")

    def sample(self):
        if self.error:
            return {"error": self.error}
        class Value(ctypes.Structure):
            _fields_ = [("status", w.DWORD), ("value", ctypes.c_double)]
        try:
            self._ok(self.api.PdhCollectQueryData(self.handle))
            result = {}
            for name, counter in self.counters.items():
                value = Value()
                self._ok(self.api.PdhGetFormattedCounterValue(counter, 0x200, None, ctypes.byref(value)))
                if value.status not in (0, 1):
                    raise OSError(f"PDH counter status 0x{value.status:08x}")
                result[name] = value.value
            return result
        except OSError as error:
            return {"error": str(error)}

    def close(self):
        if self.handle:
            self.api.PdhCloseQuery(self.handle)
            self.handle = None


class PagingCounters(PdhCounters):
    def __init__(self):
        super().__init__((
            ("pagesInputPerSecond", r"\Memory\Pages Input/sec"),
            ("pagesOutputPerSecond", r"\Memory\Pages Output/sec"),
        ))


class SystemCpuCounters:
    """Use the provider's host aggregate where GetSystemTimes is group-local."""
    def __init__(self, api):
        self.group_count = api.processor_groups
        self.pdh = self.error = None
        if self.group_count > 1:
            # Numbered Processor Information instances can be NUMA nodes, not
            # scheduling groups. The provider's unqualified _Total spans both.
            try:
                self.pdh = PdhCounters((("cpu", r"\Processor Information(_Total)\% Processor Time"),))
            except OSError as error:
                self.error = str(error)
        elif not self.group_count:
            self.error = "no active processor groups reported"

    def sample(self, system, previous):
        source = ("GetSystemTimes" if self.group_count == 1 else
                  "PDH Processor Information(_Total)" if self.group_count > 1 else None)
        system.update(systemCpuScope="host", systemCpuSource=source,
                      systemCpuProcessorGroups=self.group_count or None)
        if self.error:
            system["systemCpuError"] = self.error
            return None
        if self.pdh is not None:
            values = self.pdh.sample()
            if "error" in values:
                system["systemCpuError"] = values["error"]
                return None
            return values["cpu"]
        if previous is not None:
            idle_key, total_key = "systemCpuIdle100ns", "systemCpuTotal100ns"
            if all(snapshot[key] is not None for snapshot in (system, previous) for key in (idle_key, total_key)):
                total = system[total_key] - previous[total_key]
                idle = system[idle_key] - previous[idle_key]
                if total > 0 and 0 <= idle <= total:
                    return 100 * (total - idle) / total
        return None

    def close(self):
        if self.pdh is not None:
            self.pdh.close()


def _safe_directory(root):
    for path in (root, *root.parents):
        if path.exists() and path.lstat().st_file_attributes & 0x400:
            raise ValueError(f"resource state cannot use a reparse point: {path}")
    root.mkdir(parents=True, exist_ok=True)


def _active(api, root):
    rows = []
    for path in sorted(root.glob("*.json")):
        row = json.loads(path.read_text(encoding="utf-8"))
        if (not isinstance(row, dict)
                or len(path.stem) != 32 or any(c not in "0123456789abcdef" for c in path.stem)
                or row.get("schemaVersion") != 1
                or not {"policy", "reservedBytes", "jobs", "cold"}.issubset(row)
                or row.get("jobName") != "Global\\CodexCargoResource-" + path.stem):
            raise ValueError(f"unrecognized build resource state; refusing to reclaim {path}")
        if row.get("quarantined"):
            raise CleanupFailed(f"unconfirmed build cleanup; inspect {path}")
        lease_path = path.with_suffix(".lock")
        handle = api.exclusive(lease_path)
        if handle is None:
            rows.append(row)
            continue
        try:
            with api.job(row["jobName"]) as job:
                if job and api.job_active(job):
                    rows.append(row)  # Owner died; retain custody until its tree is gone.
                    continue
            path.unlink()
            # Close before unlinking on Windows, still under coordination.
        finally:
            api.api.CloseHandle(handle)
        lease_path.unlink(missing_ok=True)
    return rows


def _rebalance(api, rows):
    if not rows:
        return
    rate = max(1, min(row["policy"]["cpuPercent"] for row in rows) * 100 // len(rows))
    for row in rows:
        with api.job(row["jobName"]) as handle:
            if handle:
                api.set_cpu(handle, rate)


def _admission(own, cold, rows, memory, future):
    """The admission formula for one request against active rows (policy, cold)."""
    policies = [own] + [row["policy"] for row in rows]
    available = min(
        memory["availablePhysicalBytes"] - max(p["physicalReserveBytes"] for p in policies),
        memory["commitLimitBytes"] - memory["commitBytes"] - max(p["commitReserveBytes"] for p in policies),
    ) - future
    jobs = max(1, (os.cpu_count() or 1) * min(p["cpuPercent"] for p in policies) // (100 * (len(rows) + 1)))
    base = own["coldBaseBytes" if cold else "warmBaseBytes"]
    jobs = min(jobs, (available - base) // own["memoryPerJobBytes"])
    reason = (
        "active_build_limit" if len(rows) >= min(p["maxActive"] for p in policies) else
        "cold_build_limit" if cold and sum(row["cold"] for row in rows) >= min(p["maxCold"] for p in policies) else
        "physical_or_commit_headroom" if jobs < 1 else None
    )
    return reason, jobs, base, available


# A refused request keeps an arrival ticket, waiters/<arrival_ns>-<token>.json,
# refreshed (mtime) on each of its passes. Tickets are read and written only
# under coordination.lock. A ticket not refreshed within WAITER_ACTIVE_SECONDS
# (dead, abandoned, cancelled or lane-blocked owner) holds nobody back.
WAITER_ACTIVE_SECONDS = 1.0
WAITER_PRUNE_SECONDS = 60.0
_WAITER_NAME = re.compile(r"\d{20}-[0-9a-f]{32}\.json")
_POLICY_FIELDS = ("maxActive", "maxCold", "cpuPercent", "memoryPerJobBytes", "coldBaseBytes",
                  "warmBaseBytes", "physicalReserveBytes", "commitReserveBytes")


def _waiter(path):
    try:
        data = json.loads(path.read_text(encoding="utf-8"))
    except (OSError, ValueError):
        return None
    if (not isinstance(data, dict) or data.get("schemaVersion") != 1 or type(data.get("cold")) is not bool
            or not isinstance(data.get("policy"), dict)
            or any(type(data["policy"].get(key)) is not int or data["policy"][key] < 1 for key in _POLICY_FIELDS)):
        return None  # Unrecognized or partially written: never holds anyone back.
    return data


def _waiters(root, own_name):
    """Live waiters that arrived before own_name, oldest first.

    A refused request yields only to older waiters that the unchanged formula
    would admit (simulated in arrival order); an older waiter refused by a cap or
    headroom never holds back a later request that fits. Long-stale tickets are
    removed here, under coordination.
    """
    folder = root / "waiters"
    try:
        names = sorted(entry.name for entry in os.scandir(folder))
    except FileNotFoundError:
        return []
    now = time.time()
    older = []
    for name in names:
        if name == own_name or not _WAITER_NAME.fullmatch(name):
            continue
        path = folder / name
        try:
            # Stat the file itself: directory-entry timestamps can lag on NTFS.
            age = abs(now - os.stat(path).st_mtime)  # A clock step back must not keep a dead ticket live.
        except OSError:
            continue
        if age > WAITER_PRUNE_SECONDS:
            with contextlib.suppress(OSError):
                path.unlink()
        elif age <= WAITER_ACTIVE_SECONDS and name < own_name:
            waiter = _waiter(path)
            if waiter is not None:
                older.append(waiter)
    return older


def _jobs_value(value, logical):
    if value == "default":
        return logical
    jobs = int(value)
    if jobs == 0:
        raise ValueError("Cargo jobs cannot be zero")
    return max(1, logical + jobs) if jobs < 0 else jobs


def _jobs_option_edits(command, start, jobs, logical, *, option="--jobs", short_jobs=True):
    edits = []
    i = start
    while i < len(command):
        token = command[i]
        if token == "--":
            break
        # An option's data is not a job flag. In particular a quoted watch
        # --config value is already one argv element, not another option.
        if token in {"--config", "--target-dir", "--manifest-path", "--target", "--profile", "--cargo-profile",
                     "-p", "--package", "-F", "--features", "--bin", "--example", "--test", "--bench",
                     "--exclude", "--color", "-Z"}:
            i += 2
            continue
        first = i
        cluster = re.fullmatch(r"-([qvrhVln]*)j(.*)", token) if short_jobs else None
        if token == option or (short_jobs and token == "-j") or (cluster and not cluster[2]):
            if i + 1 == len(command) or command[i + 1] == "--":
                raise ValueError(f"{token} requires a Cargo job count")
            i += 1
            count = command[i].removeprefix("=")
        elif token.startswith(option + "="):
            count = token.split("=", 1)[1]
        elif cluster:
            count = cluster[2].removeprefix("=")
        else:
            i += 1
            continue
        jobs = min(jobs, _jobs_value(count, logical))
        prefix = ("-" + cluster[1],) if cluster and cluster[1] else ()
        i += 1
        edits.append((first, i, prefix))
    edits.insert(0, (start, start, (option, str(jobs))))
    return edits, jobs


def budget_command(command, jobs, env):
    """Clamp explicit CLI jobs on known Cargo builds; opaque wrappers get the env cap."""
    from scripts.build.rust_build_status import (
        CARGO_COMPILING_COMMANDS,
        CARGO_NEXTEST_COMMANDS,
        NEXTEST_GLOBAL_OPTIONS_WITH_VALUES,
        _cargo_program_index,
        _cargo_subcommand_index,
        _cargo_watch_arg_edits,
        _cargo_watch_execs,
        _cargo_watch_words,
    )

    result = list(command)
    logical = os.cpu_count() or 1
    if env.get("CARGO_BUILD_JOBS"):
        jobs = min(jobs, _jobs_value(env["CARGO_BUILD_JOBS"], logical))
    cargo_index = _cargo_program_index(result)
    if cargo_index is None:
        return result, jobs
    subcommand = _cargo_subcommand_index(result[cargo_index:])
    if subcommand is None:
        return result, jobs
    index = cargo_index + subcommand
    command_name = result[index]
    if command_name == "watch":
        execs, insertion, _, shell = _cargo_watch_execs(result, index)
        if not execs:
            execs = [(insertion + 1, "", "check")]
            result[insertion:insertion] = ["-x", "check"]
        caps = []
        for exec_index, prefix, text in execs:
            words = _cargo_watch_words(text, shell=shell)
            argv = [word[0] for word in words]
            if argv and argv[0] == "clean":
                continue
            if not argv or argv[0] not in CARGO_COMPILING_COMMANDS:
                raise ValueError("Cargo resource budget requires a known Cargo watch build command")
            edits, cap = _jobs_option_edits(argv, 1, jobs, logical)
            caps.append(cap)
            result[exec_index] = prefix + _cargo_watch_arg_edits(text, words, edits, shell=shell)
        # Cargo-watch chains exec commands serially. Reserve enough for its
        # largest child, but leave each child's smaller explicit cap intact.
        return result, max(caps, default=jobs)
    option, short_jobs = "--jobs", True
    if command_name == "nextest":
        nextest = _cargo_subcommand_index(
            result, start_index=index + 1,
            global_options_with_values=NEXTEST_GLOBAL_OPTIONS_WITH_VALUES | {"--config"},
        )
        if nextest is None or result[nextest] not in CARGO_NEXTEST_COMMANDS:
            return result, jobs
        end = result.index("--", nextest + 1) if "--" in result[nextest + 1:] else len(result)
        # Already-built binaries and archives do not compile. Adding a
        # Nextest build option would conflict with those valid reuse paths.
        if result[nextest] != "archive" and any(
            token.partition("=")[0] in {"--archive-file", "--binaries-metadata"}
            for token in result[nextest + 1:end]
        ):
            return result, jobs
        index = nextest
        option, short_jobs = "--build-jobs", False
    elif command_name not in CARGO_COMPILING_COMMANDS:
        return result, jobs
    elif command_name == "llvm-cov" and index + 1 < len(result):
        mode = result[index + 1]
        if mode in {"report", "clean", "show-env"}:
            return result, jobs
        if mode in {"run", "test", "nextest", "nextest-archive"}:
            index += 1
        if mode in {"nextest", "nextest-archive"}:
            option, short_jobs = "--build-jobs", False
    edits, jobs = _jobs_option_edits(result, index + 1, jobs, logical, option=option, short_jobs=short_jobs)
    for first, end, replacement in reversed(edits):
        result[first:end] = replacement
    return result, jobs


class BuildResourcesBusy(RuntimeError):
    pass


class BuildLease:
    PROGRESS_SECONDS = 60.0

    def __init__(self, env, cold, record):
        self.api = WindowsResources()
        self.env, self.cold, self.record = env, cold, record
        self.root = resource_root(env)
        _safe_directory(self.root)
        self.policy = policy(env)
        self.token = uuid.uuid4().hex
        self.path = self.root / (self.token + ".json")
        self.job_name = "Global\\CodexCargoResource-" + self.token
        self.handle = None
        self.job = None
        self.paging = None
        self.system_cpu = None
        self.last_poll = 0.0
        self.started_at = None
        self.rows = []
        self.wait_started = None
        self.wait_reasons = set()
        self.progress_reported_at = None
        self.coordination_reported_at = float("-inf")
        self.finished = False
        self.receipt_path = self.root / "receipts" / (self.token + ".json")
        self.record["receiptPath"] = str(self.receipt_path)
        self.waiter_path = None  # Named at the first coordinated pass; a pruned ticket keeps its place.
        self.waiter_cold = None  # The registered ticket's cold value; None while no ticket exists.

    def acquire(self, *, wait=True):
        if self.wait_started is None:
            self.wait_started = time.perf_counter()
        started = self.wait_started
        reasons = self.wait_reasons
        while True:
            check_operation()
            coordination = contextlib.ExitStack()
            try:
                coordination.enter_context(self.api.coordination(self.root))
            except ResourceCoordinationTimeout as busy:
                # A holder stalled past the grace: a refused pass, retried like
                # the others (bounded by check_operation or the caller).
                reasons.add("coordination_lock_busy")
                now = time.perf_counter()
                if now - self.coordination_reported_at >= 60:
                    self.coordination_reported_at = now
                    print(f"waiting for global Cargo resources: {busy}; retrying", file=sys.stderr)
                self.record.update(status="waiting", waitReasons=sorted(reasons),
                                   resourceWaitMs=(now - started) * 1000)
                if not wait:
                    return False
                time.sleep(0.25)
                continue
            with coordination:
                rows = _active(self.api, self.root)
                memory = self.api.snapshot()
                future = 0
                for row in rows:
                    with self.api.job(row["jobName"]) as job:
                        used = self.api.job_memory(job) if job else 0
                    future += max(0, row["reservedBytes"] - used)
                reason, jobs, base, available = _admission(self.policy, self.cold, rows, memory, future)
                ahead = []
                if self.waiter_path is None:
                    self.waiter_path = self.root / "waiters" / f"{time.time_ns():020d}-{self.token}.json"
                reserved = 0
                for waiter in _waiters(self.root, self.waiter_path.name):
                    verdict, granted, start, _ = _admission(
                        waiter["policy"], waiter["cold"], rows + ahead, memory, future + reserved)
                    if verdict is None:
                        ahead.append(waiter)
                        reserved += start + granted * waiter["policy"]["memoryPerJobBytes"]
                if ahead and reason is None:
                    queued, granted, _, _ = _admission(
                        self.policy, self.cold, rows + ahead, memory, future + reserved)
                    if queued is None:
                        jobs = granted  # Leave the admissible older waiters their reservations.
                    else:
                        reason = "earlier_waiter"
                if reason is None:
                    self.command, jobs = budget_command(self.record["command"], jobs, self.env)
                    self.row = {"schemaVersion": 1, "jobName": self.job_name, "pid": os.getpid(),
                                "cold": self.cold, "jobs": jobs, "policy": self.policy,
                                "reservedBytes": base + jobs * self.policy["memoryPerJobBytes"]}
                    self.handle = self.api.exclusive(self.path.with_suffix(".lock"))
                    if self.handle is None:
                        raise RuntimeError("new resource lease unexpectedly exists")
                    write_json_atomic(self.path, self.row, exclusive=True)
                    self._dequeue()
                    _rebalance(self.api, rows + [self.row])
                    self.record.update(status="admitted", jobs=jobs, cold=self.cold,
                        policy=self.policy, admissionMemory=memory, reservedBytes=self.row["reservedBytes"],
                        resourceWaitMs=(time.perf_counter() - started) * 1000,
                        waitReasons=sorted(reasons), activeAtAdmission=len(rows) + 1)
                    return True
                self._enqueue()
                now = time.perf_counter()
                if reason not in reasons:
                    print(f"waiting for global Cargo resources: {reason}", file=sys.stderr)
                    reasons.add(reason)
                    self.progress_reported_at = now
                elif wait and now - (self.progress_reported_at or started) >= self.PROGRESS_SECONDS:
                    # A wait=False caller (the lane reservation) reports its own cadence.
                    self.progress_reported_at = now
                    holders = ", ".join(
                        f"pid {row.get('pid', '?')} ({'cold' if row['cold'] else 'warm'}, {row['jobs']} jobs, "
                        f"{row['reservedBytes'] / GIB:.1f} GiB reserved)" for row in rows) or "none"
                    earlier = f"; {len(ahead)} earlier admissible request(s) first" if ahead else ""
                    print(f"still waiting for global Cargo resources: {reason} after {now - started:.0f}s; "
                          f"{len(rows)} active build(s): {holders}; admission headroom {available / GIB:.1f} GiB, "
                          f"one job needs {(base + self.policy['memoryPerJobBytes']) / GIB:.1f} GiB{earlier}", file=sys.stderr)
                self.record.update(status="waiting", waitReasons=sorted(reasons),
                                   resourceWaitMs=(time.perf_counter() - started) * 1000)
            if not wait:
                return False
            # Never hold coordination while sleeping or waiting on a lane/tree.
            time.sleep(0.25)

    def _enqueue(self):
        """Register or refresh this request's arrival ticket; under coordination."""
        cold = bool(self.cold)
        if self.waiter_cold == cold:
            try:
                os.utime(self.waiter_path)
                return
            except FileNotFoundError:
                pass  # Pruned while away (e.g. lane-blocked): re-register in the same place.
            except OSError as error:
                self.record["waiterError"] = f"{type(error).__name__}: {error}"
                return
        try:
            if self.waiter_cold is None:
                _safe_directory(self.waiter_path.parent)
            self.waiter_path.write_text(json.dumps({"schemaVersion": 1, "pid": os.getpid(), "cold": cold,
                                                    "policy": self.policy}), encoding="utf-8")
            self.waiter_cold = cold
        except (OSError, ValueError) as error:
            # Without a ticket this request is simply unordered, as before.
            self.record["waiterError"] = f"{type(error).__name__}: {error}"

    def _dequeue(self):
        """Remove this request's arrival ticket; under coordination."""
        if self.waiter_cold is None:
            return
        try:
            self.waiter_path.unlink(missing_ok=True)
            self.waiter_cold = None
        except OSError as error:
            # An unrefreshed ticket stops counting within WAITER_ACTIVE_SECONDS.
            self.record["waiterError"] = f"{type(error).__name__}: {error}"

    def _withdraw(self):
        """Leave the arrival order when a request ends without admission."""
        if self.waiter_cold is None:
            return
        try:
            with self.api.coordination(self.root, cancellable=False):
                self._dequeue()
        except ResourceCoordinationTimeout:
            self._dequeue()  # Best effort; a reader's open handle can refuse it.

    def ready(self, job):
        self.job = job
        self.started_at = time.perf_counter()
        try:
            with self.api.coordination(self.root):
                _rebalance(self.api, _active(self.api, self.root))
        except ResourceCoordinationTimeout:
            # A stalled holder must not stop the build; later polls rebalance.
            self.record["coordinationSkips"] = self.record.get("coordinationSkips", 0) + 1
        self.paging = PagingCounters()
        self.system_cpu = SystemCpuCounters(self.api)
        self.record["hostLogicalProcessorCount"] = self.api.host_processor_count
        self.poll()

    def poll(self, force=False):
        scheduled_at = time.perf_counter()
        if not self.job or (not force and scheduled_at - self.last_poll < 0.5):
            return
        self.last_poll = scheduled_at
        try:
            with self.api.coordination(self.root):
                rows = _active(self.api, self.root)
                _rebalance(self.api, rows)
                rate = self.api.cpu_rate(self.job.handle)
        except ResourceCoordinationTimeout:
            # A stalled holder must not kill the running build: skip this sample.
            self.record["coordinationSkips"] = self.record.get("coordinationSkips", 0) + 1
            return
        job = self.job.build_resource_receipt()
        observed_at = time.perf_counter()  # Timestamp the CPU observation, not the earlier lock attempt.
        system = self.api.snapshot()
        previous = self.rows[-1] if self.rows else None
        system_percent = self.system_cpu.sample(system, previous["system"] if previous else None) if self.system_cpu else None
        sample = {"elapsedSeconds": observed_at - self.started_at, "activeBuilds": len(rows),
                  "cpuRate": rate, "job": job, "system": system,
                  "paging": self.paging.sample() if self.paging else {"error": "not initialized"}}
        if previous is not None:
            elapsed = sample["elapsedSeconds"] - previous["elapsedSeconds"]
            host_count = self.api.host_processor_count
            sample["buildCpuPercentOfHost"] = 100 * (
                job["totalCpuSeconds"] - previous["job"]["totalCpuSeconds"]
            ) / (elapsed * host_count) if elapsed > 0 and host_count else None
            sample["systemCpuPercent"] = system_percent
        self.rows.append(sample)

    def stopped(self, job):
        # The tree has stopped (or cleanup failed); a final poll may still wait for coordination.
        stopped_at = time.perf_counter()
        try:
            try:
                terminal = job.build_resource_receipt()
                elapsed = stopped_at - self.started_at if self.started_at is not None else 0
                host_count = self.api.host_processor_count
                self.record.update(terminal=terminal, compileTreeMs=elapsed * 1000,
                    averageCpuPercentOfHost=100 * terminal["totalCpuSeconds"] / (elapsed * host_count)
                    if elapsed > 0 and host_count else None)
            finally:
                try:
                    self.poll(force=True)
                except Exception as error:
                    self.record["measurementError"] = f"{type(error).__name__}: {error}"
        except Exception as error:
            # Telemetry failure must not mask the command or cleanup failure.
            self.record["measurementError"] = f"{type(error).__name__}: {error}"
        finally:
            if self.paging:
                self.paging.close()
            if self.system_cpu:
                self.system_cpu.close()
            self.job = None

    def release(self, quarantined=False):
        if self.handle is None:
            return
        try:
            with self.api.coordination(self.root, cancellable=False):
                if quarantined:
                    write_json_atomic(self.path, {**self.row, "quarantined": True})
                else:
                    self.path.unlink(missing_ok=True)
                self.api.api.CloseHandle(self.handle)
                self.handle = None
                if not quarantined:
                    self.path.with_suffix(".lock").unlink(missing_ok=True)
                    _rebalance(self.api, _active(self.api, self.root))
        except ResourceCoordinationTimeout:
            if quarantined:
                # Runs while CleanupFailed propagates: raising would replace it
                # and skip the callers' lane quarantine. The lease lock is still
                # held, so _active cannot reclaim the row; the replace is atomic.
                try:
                    write_json_atomic(self.path, {**self.row, "quarantined": True})
                    self.record["quarantineWrittenWithoutCoordination"] = True
                except OSError as error:
                    self.record["quarantineWriteError"] = f"{type(error).__name__}: {error}"
            else:
                # The lease lock closes below; the next coordination holder's
                # _active reclaims the unheld row once its job has no processes.
                self.record["releaseDeferred"] = True
        finally:
            if self.handle is not None:
                self.api.api.CloseHandle(self.handle)
                self.handle = None

    def finish(self, quarantined=False):
        if self.finished:
            return
        # Lease finalization is single-owner even if its receipt write fails.
        self.finished = True
        try:
            try:
                self._withdraw()
            finally:
                self.release(quarantined=quarantined)
        finally:
            record = self.record
            record["samples"] = self.rows
            record["measurementScope"] = {
                "jobPeaks": "kernel lifetime committed-memory peaks; not resident working set or pagefile I/O",
                "systemMemory": "0.5s samples; observed peak is not a lifetime system peak",
                "buildCpu": "owning job lifetime CPU time divided by elapsed time and active host logical processor count",
                "systemCpu": "whole-host interval utilization; unavailable when host-wide counters cannot be read",
                "paging": "PDH system-wide physical page input/output rates; not attributable to this build",
                "pageFaults": "job faults include soft faults; not a hard-paging count",
                "resourceWait": "elapsed resource admission interval, including retried lane probes",
            }
            if self.rows:
                record["sampledPeakSystemCommitBytes"] = max(row["system"]["commitBytes"] for row in self.rows)
                record["sampledMinimumAvailablePhysicalBytes"] = min(row["system"]["availablePhysicalBytes"] for row in self.rows)
            write_json_atomic(self.receipt_path, record, exclusive=True)


def _inherited_lease(env):
    token = env.get(PREFIX + "LEASE")
    if not token:
        return None
    if len(token) != 32 or any(char not in "0123456789abcdef" for char in token):
        raise ValueError("invalid inherited Cargo resource lease")
    api = WindowsResources()
    row = json.loads((resource_root(env) / (token + ".json")).read_text(encoding="utf-8"))
    if not isinstance(row, dict) or row.get("quarantined") or row.get("jobName") != "Global\\CodexCargoResource-" + token:
        raise ValueError("inherited Cargo resource lease is invalid or quarantined")
    with api.job(row["jobName"]) as job:
        member = w.BOOL()
        if not job or not api.api.IsProcessInJob(api.api.GetCurrentProcess(), job, ctypes.byref(member)) or not member.value:
            raise ValueError("inherited Cargo resource lease does not own this process")
    return row


def run_build(command, *, cold=True, resource_record=None, lane_wait_ms=0.0, lease=None, wait=True, **kwargs):
    """One owned compilation; nested managed wrappers share their owning lease."""
    if os.name != "nt":
        raise ValueError("adaptive build resources require Windows")
    inherited_env = kwargs.pop("env", None)
    env = dict(os.environ if inherited_env is None else inherited_env)
    record = resource_record if resource_record is not None else {}
    record.update(schemaVersion=1, command=list(command), laneWaitMs=lane_wait_ms,
                  status="pending", samples=[], startedUtc=time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()))
    inherited = _inherited_lease(env) if lease is None else None
    if inherited is not None:
        adjusted, jobs = budget_command(command, inherited["jobs"], env)
        record.update(status="inherited", jobs=jobs, parentJob=inherited["jobName"], executedCommand=adjusted)
        return run_owned(adjusted, env={**env, "CARGO_BUILD_JOBS": str(jobs)}, **kwargs)
    lease = lease if lease is not None else BuildLease(env, cold, record)

    try:
        if lease.handle is None and not lease.acquire(wait=wait):
            raise BuildResourcesBusy("global Cargo resources are busy; command was not executed")
        # Admission may precede target-dir/message-format insertion by the lane
        # owner. Reapply the selected job cap to the final, owned command.
        lease.command, _ = budget_command(command, record["jobs"], env)
        env.update({PREFIX + "LEASE": lease.token, PREFIX + "RESOURCE_ROOT": str(lease.root),
                    "CARGO_BUILD_JOBS": str(record["jobs"])})
        record["executedCommand"] = lease.command
        print(f"Cargo resource budget: jobs={record['jobs']}, cold={lease.cold}; {lease.receipt_path}", file=sys.stderr)
        result = run_owned(lease.command, env=env, job_name=lease.job_name,
                           on_job_ready=lease.ready, on_job_stopped=lease.stopped, on_poll=lease.poll, **kwargs)
        record.update(status="complete" if result.returncode == 0 else "failed", exitCode=result.returncode)
    except BaseException as error:
        quarantine = isinstance(error, CleanupFailed)
        record.update(status="busy" if isinstance(error, BuildResourcesBusy) else "failed",
                      error=f"{type(error).__name__}: {error}")
        try:
            lease.finish(quarantined=quarantine)
        except OSError as receipt_error:
            if not quarantine:
                raise
            detail = f"Cargo lease finalization failed: {receipt_error}"
            add_note = getattr(error, "add_note", None)
            if add_note is not None:
                add_note(detail)
            else:
                print(detail, file=sys.stderr)
        raise
    else:
        lease.finish(quarantined=False)
        return result
