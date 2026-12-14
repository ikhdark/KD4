"""Windows managed-build admission. Lane custody remains with the lane owner.

Cargo jobs are selected once. Named owning jobs enforce a shared, adaptive CPU
ceiling for whole trees; physical/commit admission is predictive, not an OOM
guarantee. No daemon, machine setup, or hard memory limits.
Refused requests that fit are admitted in arrival order (see _waiters).
"""
from __future__ import annotations

from collections import deque
from collections.abc import Sequence
from concurrent.futures import CancelledError
import contextlib
import ctypes
from ctypes import wintypes as w
from functools import lru_cache
from itertools import islice
import hashlib
import json
import os
from pathlib import Path
import re
import shlex
import subprocess
import sys
import time
import tomllib
import uuid

from scripts.build.rust_tool_env import compiler_creation_flags
from scripts.common.atomic_json import write_json_atomic
from scripts.common.process_owner import CleanupFailed, check_operation, run_owned

GIB = 1024 ** 3
PREFIX = "CODEX_CARGO_BUILD_"


def _integer(env, name, default, minimum=1, maximum=None):
    value = int(env.get(PREFIX + name, str(default)))
    if value < minimum or (maximum is not None and value > maximum):
        raise ValueError(f"{PREFIX + name} is outside its supported range")
    return value


def _main_checkout(checkout):
    """The checkout that owns a linked Git worktree's repository, else `checkout`.

    Admission is for the whole machine. A build started in a worktree joins the
    pool of the checkout it belongs to and reads that checkout's settings; the
    worktree has neither an untracked settings file nor a pool of its own.
    """
    try:
        pointer = (checkout / ".git").read_text(encoding="utf-8")
        if not pointer.startswith("gitdir:"):
            return checkout
        linked = checkout / pointer.removeprefix("gitdir:").strip()
        common = Path(os.path.abspath(linked / (linked / "commondir").read_text(encoding="utf-8").strip()))
    except (OSError, ValueError):
        return checkout  # An ordinary checkout: .git is a directory.
    return common.parent if common.name == ".git" else checkout


def resource_root(env):
    if PREFIX + "RESOURCE_ROOT" in env:
        path = Path(env[PREFIX + "RESOURCE_ROOT"])
        if not path.is_absolute():
            raise ValueError(f"{PREFIX}RESOURCE_ROOT must be an absolute path: {path}")
        return Path(os.path.abspath(path))
    # One pool per machine: the main checkout's own ignored build state.
    owner = _main_checkout(Path(__file__).resolve().parents[2])
    return (owner / ".local/builds/resources").absolute()


def shared_defaults(*, record=None):
    """Pool defaults for KD4 and KDA: KD4's scripts/build/build-resources.toml."""
    owner = _main_checkout(Path(__file__).resolve().parents[2])
    for root in (owner, owner.parent / "kd4"):
        path = root / "scripts/build/build-resources.toml"
        try:
            raw = path.read_bytes()
            defaults = tomllib.loads(raw.decode("utf-8").replace("\r\n", "\n").replace("\r", "\n"))
        except FileNotFoundError:
            continue
        except (OSError, ValueError) as error:
            raise ValueError(f"cannot read shared Cargo resource policy under {root}: {error}") from error
        if record is not None:
            record["policySource"] = {"path": str(path), "sha256": hashlib.sha256(raw).hexdigest()}
        return defaults
    if record is not None:
        record["policySource"] = None  # No file supplied the literal defaults.
    return {}


def policy(env, *, record=None):
    shared = shared_defaults(record=record)

    def setting(name, fallback, **limits):
        # The literal applies only where no KD4 checkout supplies the shared
        # file. Keep it equal to that file's value: admission applies the
        # strictest policy among the active builds, so one build that falls
        # back to a tighter literal queues every other build with it.
        return _integer(env, name, shared.get(name, fallback), **limits)

    max_active = setting("MAX_ACTIVE", 10)
    return {
        "maxActive": max_active,
        "maxCold": setting("MAX_COLD", max_active),
        "cpuPercent": setting("CPU_PERCENT", 100, maximum=100),
        "memoryPerJobBytes": setting("MEMORY_PER_JOB_MIB", 256) * 1024 ** 2,
        "coldBaseBytes": setting("COLD_BASE_MIB", 4096) * 1024 ** 2,
        "warmBaseBytes": setting("WARM_BASE_MIB", 2048) * 1024 ** 2,
        "physicalReserveBytes": setting("PHYSICAL_RESERVE_MIB", 2048) * 1024 ** 2,
        "commitReserveBytes": setting("COMMIT_RESERVE_MIB", 2048) * 1024 ** 2,
    }


@lru_cache(maxsize=1)
def _boot_id():
    """Optional Windows kernel boot ID, matching the Rust lease schema."""
    try:
        query = ctypes.WinDLL("ntdll").NtQuerySystemInformation
        query.argtypes = [w.ULONG, w.LPVOID, w.ULONG, ctypes.POINTER(w.ULONG)]
        query.restype = w.LONG
        data, returned = (ctypes.c_uint64 * 8)(), w.ULONG()
        status = query(90, data, ctypes.sizeof(data), ctypes.byref(returned))
    except (AttributeError, OSError):
        return None
    if status >= 0 and returned.value >= 16 and (data[0] or data[1]):
        return f"{data[0]:016x}{data[1]:016x}"
    return None


def _lease_has_live_custody(api, row):
    with api.job(row["jobName"]) as job:
        if job is not None:
            return bool(api.job_active(job))
    if not (row.get("quarantined") or row.get("cleanupPending")):
        return False
    # The exclusive lease lock and a missing Job alone do not prove cleanup.
    # Retain explicit quarantine, unknown boot identity and preservation cases.
    before, now = row.get("bootId"), _boot_id()
    if not (isinstance(before, str) and re.fullmatch(r"(?!0{32})[0-9a-f]{32}", before) and now):
        return True
    if before != now:
        return False
    if (row.get("quarantined", False) is not False or row.get("cleanupPending") is not True
            or row.get("preserveDescendants", False) is not False):
        return True
    pid = row.get("pid")
    return not (type(pid) is int and 0 < pid <= 0xFFFFFFFF and api.build_tree_absent(pid))


class ResourceStateError(ValueError):
    """Shared pool state is uncertain; do not admit or loosen existing caps."""


class ResourceCoordinationTimeout(TimeoutError):
    """Another process kept coordination.lock past the caller's grace."""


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


class _PerformanceInfo(ctypes.Structure):
    _fields_ = [("cb", w.DWORD)] + [(name, ctypes.c_size_t) for name in (
        "commit", "limit", "peak", "physical", "available", "cache",
        "kernel", "paged", "nonpaged", "page",
    )] + [(name, w.DWORD) for name in ("handles", "processes", "threads")]


class _PdhValue(ctypes.Structure):
    _fields_ = [("status", w.DWORD), ("value", ctypes.c_double)]


class _ProcessEntry(ctypes.Structure):
    """PROCESSENTRY32W, including the pointer-sized default heap ID."""
    _fields_ = [
        ("size", w.DWORD), ("usage", w.DWORD), ("pid", w.DWORD),
        ("heap", ctypes.c_size_t), ("module", w.DWORD), ("threads", w.DWORD),
        ("parent", w.DWORD), ("priority", w.LONG), ("flags", w.DWORD),
        ("image", w.WCHAR * 260),
    ]


class WindowsResources:
    def __init__(self):
        if os.name != "nt":
            raise ValueError("managed resource admission requires Windows")
        self.api = ctypes.WinDLL("kernel32", use_last_error=True)
        signatures = {
            "CreateFileW": ([w.LPCWSTR, w.DWORD, w.DWORD, w.LPVOID, w.DWORD, w.DWORD, w.HANDLE], w.HANDLE),
            "CloseHandle": ([w.HANDLE], w.BOOL),
            "CreateToolhelp32Snapshot": ([w.DWORD, w.DWORD], w.HANDLE),
            "Process32FirstW": ([w.HANDLE, ctypes.POINTER(_ProcessEntry)], w.BOOL),
            "Process32NextW": ([w.HANDLE, ctypes.POINTER(_ProcessEntry)], w.BOOL),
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
        self.performance_query = ctypes.WinDLL("psapi", use_last_error=True).GetPerformanceInfo
        self.performance_query.argtypes = [ctypes.POINTER(_PerformanceInfo), w.DWORD]
        self.performance_query.restype = w.BOOL

    def exclusive(self, path):
        handle = self.api.CreateFileW(str(path), 0xC0000000, 0, None, 4, 0x80, None)
        if handle == ctypes.c_void_p(-1).value:
            error = ctypes.get_last_error()
            if error in (32, 33):
                return None
            raise ctypes.WinError(error)
        return handle

    @contextlib.contextmanager
    def coordination(self, root, *, cancellable=True, timeout=10.0, on_wait=None):
        deadline = time.monotonic() + timeout
        path = root / "coordination.lock"
        # Stagger processes that begin retrying together, without a random
        # source in the critical path. Cancellation is checked on each attempt.
        delay = 0.018 + (os.getpid() % 17) * 0.00025
        heartbeat_at = 0.0
        while True:
            if cancellable:
                check_operation()
            now = time.monotonic()
            if on_wait is not None and now >= heartbeat_at:
                on_wait()
                heartbeat_at = now + WAITER_ACTIVE_SECONDS / 4
            handle = self.exclusive(path)
            if handle is not None:
                break
            remaining = deadline - time.monotonic()
            if remaining <= 0:
                raise ResourceCoordinationTimeout("build resource coordination lock did not become free")
            time.sleep(min(delay, remaining))
            delay = min(0.10, delay * 1.5)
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

    def build_tree_absent(self, owner_pid):
        # Called only after _active fences the row and observes no named Job.
        # Owned builds are assigned suspended to a kill-on-close Job before
        # resume. Also cover the pre-assignment window (direct child), PID
        # reuse and build processes still draining after the last handle closes.
        snapshot = self.api.CreateToolhelp32Snapshot(0x2, 0)  # TH32CS_SNAPPROCESS
        if not snapshot or snapshot == ctypes.c_void_p(-1).value:
            return False
        try:
            entry = _ProcessEntry()
            entry.size = ctypes.sizeof(entry)
            if not self.api.Process32FirstW(snapshot, ctypes.byref(entry)):
                return False
            saw_self = False
            while True:
                if entry.size < ctypes.sizeof(entry):
                    return False
                if owner_pid in (entry.pid, entry.parent):
                    return False
                saw_self |= entry.pid == os.getpid()
                image = entry.image.lower().removesuffix(".exe")
                if (image in {"cargo", "rustc", "rustdoc", "rustup", "clippy-driver",
                              "link", "lld-link", "rust-lld"}
                        or image.startswith(("cargo-", "build-script-"))):
                    return False
                entry.size = ctypes.sizeof(entry)
                ctypes.set_last_error(0)
                if not self.api.Process32NextW(snapshot, ctypes.byref(entry)):
                    return saw_self and ctypes.get_last_error() == 18  # ERROR_NO_MORE_FILES
        finally:
            self.api.CloseHandle(snapshot)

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
        return value[1] if value[0] == 5 else None

    def snapshot(self):
        info = _PerformanceInfo()
        info.cb = ctypes.sizeof(info)
        if not self.performance_query(ctypes.byref(info), info.cb):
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
        try:
            self._ok(self.api.PdhCollectQueryData(self.handle))
            result = {}
            for name, counter in self.counters.items():
                value = _PdhValue()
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


def _active(api, root, *, cache=None):
    """Read live leases, optionally reusing immutable JSON for telemetry."""
    rows, live_cache = [], {}
    reclaimed = False
    for path in sorted(root.glob("*.json")):
        try:
            stamp = None
            cached = None
            if cache is not None:
                # Protocol writers publish by atomic replacement, including the
                # emergency quarantine path. No stable file ID means no cache hit.
                info = path.stat()
                if info.st_ino:
                    stamp = info.st_dev, info.st_ino, info.st_ctime_ns, info.st_mtime_ns, info.st_size
                    cached = cache.get(path)
            row = cached[1] if cached and cached[0] == stamp else json.loads(path.read_text(encoding="utf-8"))
            if (not isinstance(row, dict)
                    or len(path.stem) != 32 or any(c not in "0123456789abcdef" for c in path.stem)
                    or row.get("schemaVersion") != 1
                    or not isinstance(row.get("policy"), dict)
                    or any(type(row["policy"].get(key)) is not int or row["policy"][key] < 1 for key in _POLICY_FIELDS)
                    or row["policy"]["cpuPercent"] > 100
                    or type(row.get("reservedBytes")) is not int or row["reservedBytes"] < 1
                    or type(row.get("jobs")) is not int or row["jobs"] < 1
                    or type(row.get("cold")) is not bool
                    or ("cleanupPending" in row and type(row["cleanupPending"]) is not bool)
                    or row.get("jobName") != "Global\\CodexCargoResource-" + path.stem):
                raise ValueError("invalid lease identity or accounting fields")
        except (OSError, ValueError) as error:
            # Unknown reservations block new admission. Running jobs retain
            # their installed cap; malformed state is never reclaimed here.
            raise ResourceStateError(f"cannot authenticate build resource lease {path}: {error}") from error
        lease_path = path.with_suffix(".lock")
        handle = api.exclusive(lease_path)
        if handle is None:
            live = True
        else:
            try:
                # The publisher can quarantine outside coordination while
                # holding the lock. Fence stale cached rows before disposal.
                try:
                    observed = json.loads(path.read_text(encoding="utf-8"))
                except (OSError, ValueError) as error:
                    raise ResourceStateError(f"cannot reread build resource lease {path}: {error}") from error
                if observed != row:
                    raise ResourceStateError(f"resource lease changed during custody acquisition: {path}")
                live = _lease_has_live_custody(api, row)
                if not live:
                    path.unlink()
                    reclaimed = True
            finally:
                # Close before unlinking on Windows, still under coordination.
                api.api.CloseHandle(handle)
            if not live:
                lease_path.unlink(missing_ok=True)
        if live:
            rows.append(row)  # Includes an ownerless lease while its tree is alive.
            if stamp is not None:
                live_cache[path] = stamp, row
    if cache is not None:
        cache.clear()
        cache.update(live_cache)
    return rows, reclaimed


def cpu_ceiling(percent, active):
    """One build's CPU ceiling, in 1/100 percent of the host, in a pool of `active` builds.

    The ceiling belongs to the pool. At 100 percent the builds share the whole
    host and the scheduler divides it, so a build that is only running tests does
    not strand its share. A lower pool percentage is still split evenly, which
    keeps the pool as a whole under it.
    """
    return 10000 if percent >= 100 else max(1, percent * 100 // active)


def idle_processors(before, after, logical):
    """Logical processors left idle between two (idle, total) system-time readings."""
    if before is None or after is None or after[1] <= before[1]:
        return None
    return max(0, min(logical, int(logical * (after[0] - before[0]) / (after[1] - before[1]))))


def _pool_rate(rows):
    return cpu_ceiling(min(row["policy"]["cpuPercent"] for row in rows), len(rows))


def _ensure_cpu_rate(api, handle, rate):
    current = None
    with contextlib.suppress(OSError):
        current = api.cpu_rate(handle)
    if current != rate:
        api.set_cpu(handle, rate)


def _rebalance(api, rows, *, observed_job=None):
    if not rows:
        return
    rate = _pool_rate(rows)
    for row in rows:
        name = row["jobName"]
        if observed_job is not None and name == observed_job[0]:
            _ensure_cpu_rate(api, observed_job[1], rate)
        else:
            with api.job(name) as handle:
                if handle:
                    _ensure_cpu_rate(api, handle, rate)


# Measured over 208 builds: a build reaches 80% of its peak commit within 145 s
# in 95% of cases, and afterwards uses a median 34% of its reservation. Holding
# that unused remainder against physical memory kept a mostly idle host queued.
RAMP_SECONDS = 180.0


def _settled(unclaimed, row, now):
    """The part of an unclaimed reservation that live physical memory already reflects.

    A reservation covers the ramp after admission. It fades linearly over
    RAMP_SECONDS; from then on the memory snapshot speaks for that build.
    """
    admitted = row.get("admittedAt")
    if type(admitted) not in (int, float):
        return 0  # A row from an older participant keeps its whole claim.
    return int(unclaimed * min(1.0, max(0.0, (now - admitted) / RAMP_SECONDS)))


def _admission(own, cold, rows, memory, future, settled=0, idle=None):
    """The admission formula for one request against active rows (policy, cold).

    Commit is a hard limit, so every unclaimed reservation (`future`) is held
    against it. Physical memory is reclaimable, so only the unsettled part is.
    """
    policies = [own] + [row["policy"] for row in rows]
    available = min(
        memory["availablePhysicalBytes"] - max(p["physicalReserveBytes"] for p in policies) + settled,
        memory["commitLimitBytes"] - memory["commitBytes"] - max(p["commitReserveBytes"] for p in policies),
    ) - future
    percent = min(p["cpuPercent"] for p in policies)
    share = (host_logical_processor_count() or 1) * percent // 100
    jobs = max(1, share // (len(rows) + 1))
    if idle is not None and percent >= 100:
        # The even split assumes every active build is compiling. Builds averaged
        # 0.7 of 32 processors, so also grant what is measurably idle, up to half.
        jobs = max(jobs, min(idle, share // 2))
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


def _arrival_ticket(folder, token):
    """Allocate a monotone arrival ticket under coordination, using the pool's sequence."""
    _safe_directory(folder)
    sequence_path = folder / "sequence"
    try:
        previous = json.loads(sequence_path.read_text(encoding="utf-8"))
    except FileNotFoundError:
        previous = 0
    if type(previous) is not int or not 0 <= previous < 10**20 - 1:
        raise ValueError(f"invalid Cargo waiter sequence: {sequence_path}")
    # Older participants only write wall-clock tickets. Respect those arrivals
    # even when the sequence already exists, including after a clock step.
    with os.scandir(folder) as entries:
        previous = max(previous, max((int(entry.name[:20]) for entry in entries
                                      if _WAITER_NAME.fullmatch(entry.name)), default=0))
    order = max(time.time_ns(), previous + 1)
    if order >= 10**20:
        raise ValueError(f"Cargo waiter sequence exhausted: {sequence_path}")
    write_json_atomic(sequence_path, order)
    return folder / f"{order:020d}-{token}.json"


def _waiter(path):
    try:
        data = json.loads(path.read_text(encoding="utf-8"))
    except (OSError, ValueError):
        return None
    if (not isinstance(data, dict) or data.get("schemaVersion") != 1 or type(data.get("cold")) is not bool
            or not isinstance(data.get("policy"), dict)
            or any(type(data["policy"].get(key)) is not int or data["policy"][key] < 1 for key in _POLICY_FIELDS)
            or ("jobLimit" in data and (type(data["jobLimit"]) is not int or data["jobLimit"] < 1))):
        return None  # Unrecognized or partially written: never holds anyone back.
    return data


def _waiters(root, own_name, *, prune_only=False):
    """Live waiters older than own_name (all for a new request), oldest first.

    A refused request yields only to older waiters that the unchanged formula
    would admit (simulated in arrival order); an older waiter refused by a cap or
    headroom never holds back a later request that fits. Long-stale tickets are
    removed here, under coordination.
    """
    folder = root / "waiters"
    try:
        with os.scandir(folder) as entries:
            names = sorted(entry.name for entry in entries if _WAITER_NAME.fullmatch(entry.name))
    except FileNotFoundError:
        return []
    now = time.time()
    older = []
    for name in names:
        if name == own_name:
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
        elif not prune_only and age <= WAITER_ACTIVE_SECONDS and (own_name is None or name < own_name):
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


def _environment_job_limit(env, logical):
    limits = (_jobs_value(env[name], logical)
              for name in ("CARGO_BUILD_JOBS", PREFIX + "MAX_JOBS") if env.get(name))
    return min(limits, default=None)


_CARGO_BUILD_OPTIONS_WITH_VALUES = {
    "--config", "--target-dir", "--manifest-path", "--target", "--profile", "--cargo-profile",
    "-p", "--package", "-F", "--features", "--bin", "--example", "--test", "--bench",
    "--exclude", "--color", "-Z", "--message-format", "--crate-type", "--print",
    "--artifact-dir", "--out-dir",
}
_NEXTEST_BUILD_OPTIONS_WITH_VALUES = {
    "--test-threads", "-j", "--filter-expr", "-E", "--archive-file", "--binaries-metadata",
}


def _jobs_option_edits(command, start, jobs, logical, *, option="--jobs", short_jobs=True, configs=None):
    edits = []
    with_values = _CARGO_BUILD_OPTIONS_WITH_VALUES
    if not short_jobs:
        with_values = with_values | _NEXTEST_BUILD_OPTIONS_WITH_VALUES
    i = start
    while i < len(command):
        token = command[i]
        if token == "--":
            break
        # An option's data is not a job flag. In particular a quoted watch
        # --config value is already one argv element, not another option.
        data = _cargo_global_option(command, i, with_values, short_flags="qvrhVln")
        if data is not None:
            if configs is not None and data[0] == "--config":
                configs.append(data[1])
            i += data[2]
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


# Cargo-watch passes -x text to the selected shell, not an argv parser.
# Keep ordinary arguments' spelling and change only actual option spans.
_WATCH_SHELL_WORDS = {
    "posix": re.compile(r"""(?:[^\s'"\\;&|<>()]+|'[^']*'|"(?:\\.|[^"\\])*"|\\.)+"""),
    "cmd": re.compile(r"""(?:[^\s"&|<>()^]+|"(?:\\.|[^"\\])*")+"""),
    "powershell": re.compile(r"""(?:[^\s'"\x60;&|<>(){}]+|'(?:''|[^'])*'|"(?:\x60.|[^"\x60])*")+"""),
}


def _cargo_watch_words(command: str, *, shell: str) -> list[tuple[str, int, int]]:
    """Return shell arguments and the raw spans that produced each word."""
    if shell == "cmd":
        # cmd shell quoting is not the CRT argument quoting below. In
        # particular, \" toggles cmd's quote state but is an argv literal.
        in_quotes = False
        for char in command:
            if char in "%!\r\n" or (not in_quotes and char in "&|<>()^"):
                raise ValueError("Cargo watch exec must contain one simple Cargo command")
            if char == '"':
                in_quotes = not in_quotes
        if in_quotes:
            raise ValueError("Cargo watch exec has an unmatched cmd quote")
    if shell == "powershell" and any(char in command for char in "\u2018\u2019\u201a\u201b\u201c\u201d\u201e"):
        raise ValueError("Cargo watch exec requires straight PowerShell quotes")
    words = []
    cursor = 0
    after_separator = False
    for match in _WATCH_SHELL_WORDS[shell].finditer(command):
        gap = command[cursor:match.start()]
        raw = match[0]
        if gap.strip(" \t") or (not gap and cursor):
            raise ValueError("Cargo watch exec must contain one simple Cargo command")
        cursor = match.end()
        if shell == "cmd":
            token = re.sub(
                r'\\*"', lambda m: "\\" * (len(m[0]) // 2) + ('"' if len(m[0]) % 2 == 0 else ""),
                raw,
            )
        else:
            if raw.startswith(("#", "--%")):
                raise ValueError("Cargo watch exec cannot use shell comments or stop-parsing")
            if shell == "posix":
                fragments = re.findall(r"""'[^']*'|"(?:\\.|[^"\\])*"|\\.|[^'"\\]+""", raw)
                dynamic = [part for part in fragments if not part.startswith(("'", "\\"))]
                for part in dynamic:
                    if part.startswith('"'):
                        specials = re.finditer(r'\\["\\$\x60]|\$\(|[$\x60]', part)
                        active = [item[0] for item in specials if not item[0].startswith("\\")]
                    else:
                        active = re.findall(r'\$\(|[*$?\x60{}\[\]]', part)
                    if any(char in {"\x60", "$("} for char in active):
                        raise ValueError("Cargo watch exec cannot use command substitution")
                    if active and not after_separator:
                        raise ValueError("Cargo watch exec arguments must be literal before --")
                token = shlex.split(raw)[0]
            else:
                fragments = re.findall(r"""'(?:''|[^'])*'|"(?:\x60.|[^"\x60])*"|[^'"]+""", raw)
                token_parts = []
                for part in fragments:
                    if part.startswith("'"):
                        token_parts.append(part[1:-1].replace("''", "'"))
                    else:
                        if "\x60" in part or "$(" in part or (
                            not after_separator and (part.startswith("@") or "$" in part)
                        ):
                            raise ValueError("Cargo watch PowerShell arguments must be literal before --")
                        token_parts.append(part[1:-1] if part.startswith('"') else part)
                token = "".join(token_parts)
        words.append((token, match.start(), match.end()))
        after_separator |= token == "--"
    if command[cursor:].strip(" \t"):
        raise ValueError("Cargo watch exec must contain one simple Cargo command")
    return words


def _cargo_watch_quote(value: str, shell: str) -> str:
    if shell == "posix":
        return shlex.quote(value)
    if shell == "powershell":
        return "'" + value.replace("'", "''") + "'"
    if any(char in value for char in '%!"\r\n'):
        raise ValueError("Cargo watch lane path cannot be quoted safely for cmd")
    # Double quotes protect cmd metacharacters even when there are no spaces.
    trailing_backslashes = len(value) - len(value.rstrip("\\"))
    return '"' + value + ("\\" * trailing_backslashes) + '"'


def _cargo_watch_arg_edits(
    command: str, words: Sequence[tuple[str, int, int]],
    edits: Sequence[tuple[int, int, Sequence[str]]], *, shell: str,
) -> str:
    """Apply nonoverlapping half-open token edits without reserializing user data."""
    for first, end, replacement in sorted(edits, reverse=True):
        rendered = " ".join(_cargo_watch_quote(arg, shell) for arg in replacement)
        if first == end:
            offset = words[first - 1][2]
            command = command[:offset] + " " + rendered + command[offset:]
        else:
            command = command[:words[first][1]] + rendered + command[words[end - 1][2]:]
    return command


# Nextest's -P/--profile selects test execution policy; its Cargo build profile
# is --cargo-profile.
NEXTEST_GLOBAL_OPTIONS_WITH_VALUES = {
    "--color",
    "--manifest-path",
    "--config-file",
    "--user-config-file",
    "--tool-config-file",
    "-P",
    "--profile",
}


CARGO_COMPILING_COMMANDS = frozenset({
    "b", "c", "t", "r", "d", "rustdoc", "package", "install", "publish", "bench",
    "build", "check", "clippy", "doc", "fix", "llvm-cov", "run", "rustc", "test",
})


CARGO_NEXTEST_COMMANDS = frozenset({"archive", "run", "r", "list", "bench", "b"})


def _cargo_program_index(command: Sequence[str]) -> int | None:
    index = 0
    if len(command) > 1 and Path(command[0]).stem.lower() == "rustup" and command[1] == "run":
        index = 4 if len(command) > 2 and command[2] == "--install" else 3
    if len(command) > index and Path(command[index]).stem.lower() == "cargo":
        return index
    return None


def _validate_cargo_watch_features(value: str) -> None:
    # Cargo-watch interpolates --features raw into every selected -x command.
    # Accept literal Cargo feature lists, including shell-quoted space lists.
    body = value[1:-1] if len(value) >= 2 and value[0] == value[-1] and value[0] in "'\"" else value
    if not re.fullmatch(r"[\w+./?][\w+./?-]*(?:[, ]+[\w+./?][\w+./?-]*)*[,]?", body):
        raise ValueError("Cargo watch --features must be a literal Cargo feature list")


def _cargo_watch_execs(
    result: list[str], subcommand_index: int, *, working_dir: Path | None = None,
) -> tuple[list[tuple[int, str, str]], int, Path, str]:
    index = subcommand_index + 1
    exec_arguments: list[tuple[int, str, str]] = []
    working_dir = working_dir or Path.cwd()
    shell = None
    watch_dir = Path()
    value_options = {
        "-d",
        "--delay",
        "--env-file",
        "-E",
        "--env",
        "--features",
        "-i",
        "--ignore",
        "-B",
        "-L",
        "--use-shell",
        "-w",
        "--watch",
        "-C",
        "--workdir",
    }
    while index < len(result):
        argument = result[index]
        # Clap also accepts -qxcheck and -qscommand. Split flag prefixes
        # before inspecting the value-taking option, preserving the flags.
        if argument.startswith("-") and not argument.startswith("--"):
            short = argument[1:]
            flags = len(short) - len(short.lstrip("cqNhV"))
            if flags and short[flags : flags + 1] in {
                "x",
                "s",
                "d",
                "i",
                "E",
                "B",
                "L",
                "w",
                "C",
            }:
                result[index : index + 1] = [
                    "-" + short[:flags],
                    "-" + short[flags:],
                ]
                index += 1
                argument = result[index]
        if argument == "--":
            if index + 1 < len(result):
                raise ValueError(
                    "Cargo watch positional commands cannot enforce a reserved target; use --exec/-x"
                )
            break
        if (
            argument.startswith("-s")
            or argument == "--shell"
            or argument.startswith("--shell=")
        ):
            raise ValueError(
                "Cargo watch --shell/-s is not allowed inside a reserved lane; use --exec/-x so --target-dir can be enforced"
            )
        if argument in {"-x", "--exec"}:
            if index + 1 >= len(result):
                raise ValueError("Cargo watch --exec/-x requires a command")
            index += 1
            exec_arguments.append((index, "", result[index]))
        elif argument.startswith("--exec="):
            exec_arguments.append(
                (index, "--exec=", argument.removeprefix("--exec="))
            )
        elif argument.startswith("-x"):
            exec_arguments.append((index, "-x", argument[2:].removeprefix("=")))
        elif argument in value_options:
            if index + 1 >= len(result):
                raise ValueError(f"Cargo watch {argument} requires a value")
            index += 1
            if argument in {"-C", "--workdir"}:
                watch_dir = Path(result[index])
            elif argument == "--use-shell":
                shell = result[index]
            elif argument == "--features":
                _validate_cargo_watch_features(result[index])
        elif argument.startswith("--workdir="):
            watch_dir = Path(argument.removeprefix("--workdir="))
        elif argument.startswith("-C"):
            watch_dir = Path(argument[2:].removeprefix("="))
        elif argument.startswith("--use-shell="):
            shell = argument.removeprefix("--use-shell=")
        elif argument.startswith("--features="):
            _validate_cargo_watch_features(argument.removeprefix("--features="))
        elif not argument.startswith("-"):
            raise ValueError(
                "Cargo watch positional commands cannot enforce a reserved target; use --exec/-x"
            )
        index += 1
    default_shell = "cmd"
    if shell is None or shell.lower() == "none":
        shell_kind = default_shell
    elif shell.lower() == "powershell":
        shell_kind = "powershell"
    elif shell.lower() == "cmd" and os.name == "nt":
        shell_kind = "cmd"
    elif Path(shell).name.removesuffix(".exe") in {"sh", "bash", "dash", "ash", "ksh", "zsh"}:
        shell_kind = "posix"
    else:
        raise ValueError("Unsupported Cargo watch shell in a reserved lane")
    return exec_arguments, index, working_dir / watch_dir, shell_kind


def budget_command(command, jobs, env, *, cwd=None, config_cache=None):
    """Apply the admitted job count to known Cargo builds; opaque wrappers get the env cap."""
    result = list(command)
    logical = host_logical_processor_count() or 1
    limit = _environment_job_limit(env, logical)
    if limit is not None:
        jobs = min(jobs, limit)
    cargo_index = _cargo_program_index(result)
    if cargo_index is None:
        return result, jobs
    subcommand = _direct_cargo_subcommand_index(result[cargo_index:])
    if subcommand is None:
        if "--" in result[cargo_index + 1:-1]:
            raise ValueError("Cargo resource budget cannot bound a subcommand after a leading --")
        return result, jobs
    index = cargo_index + subcommand
    command_name = result[index]
    cargo_cwd = Path.cwd() / (cwd or Path.cwd())
    configs = []
    i = cargo_index + 1
    if result[i].startswith("+"):
        i += 1
    while i < index:
        data = _cargo_global_option(result, i, _CARGO_GLOBAL_OPTIONS_WITH_VALUES)
        if data is None:
            i += 1
            continue
        flag, value, width = data
        if flag == "-C":
            cargo_cwd /= value
        elif flag == "--config":
            configs.append(value)
        i += width
    cargo_cwd = Path(os.path.abspath(cargo_cwd))

    def configured_jobs(values, directory, explicit):
        key = tuple(values), directory, explicit
        if config_cache is None:
            return _config_job_limit(values, env, directory, logical, explicit=explicit)
        if key not in config_cache:
            config_cache[key] = _config_job_limit(values, env, directory, logical, explicit=explicit)
        return config_cache[key]

    if command_name == "watch":
        execs, insertion, watch_cwd, shell = _cargo_watch_execs(result, index, working_dir=cargo_cwd)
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
            child_configs = []
            edits, cap = _jobs_option_edits(argv, 1, jobs, logical, configs=child_configs)
            limit = configured_jobs(child_configs, watch_cwd, explicit=len(edits) > 1)
            if limit is not None:
                cap = min(cap, limit)
                edits[0] = (1, 1, ("--jobs", str(cap)))
            caps.append(cap)
            result[exec_index] = prefix + _cargo_watch_arg_edits(text, words, edits, shell=shell)
        # Cargo-watch chains exec commands serially. Reserve enough for its
        # largest child, but leave each child's smaller explicit cap intact.
        return result, max(caps, default=jobs)
    option, short_jobs = "--jobs", True
    if command_name == "nextest":
        nextest = _direct_cargo_subcommand_index(
            result, start_index=index + 1,
            global_options_with_values=NEXTEST_GLOBAL_OPTIONS_WITH_VALUES | {"--config"},
        )
        if nextest is None:
            if "--" in result[index + 1:-1]:
                raise ValueError("Cargo resource budget cannot bound a Nextest subcommand after a leading --")
            return result, jobs
        if result[nextest] not in CARGO_NEXTEST_COMMANDS:
            return result, jobs
        i = index + 1
        while i < nextest:
            data = _cargo_global_option(result, i, NEXTEST_GLOBAL_OPTIONS_WITH_VALUES | {"--config"})
            if data is not None and data[0] == "--config":
                configs.append(data[1])
            i += data[2] if data is not None else 1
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
    edits, jobs = _jobs_option_edits(result, index + 1, jobs, logical, option=option,
                                    short_jobs=short_jobs, configs=configs)
    limit = configured_jobs(configs, cargo_cwd, explicit=len(edits) > 1)
    if limit is not None:
        jobs = min(jobs, limit)
        edits[0] = (index + 1, index + 1, (option, str(jobs)))
    for first, end, replacement in reversed(edits):
        result[first:end] = replacement
    return result, jobs


_CARGO_GLOBAL_OPTIONS_WITH_VALUES = {"--color", "--config", "-C", "-Z"}


def _cargo_global_option(command, index, global_options_with_values, *, short_flags="qvhV"):
    """Return (option, value, width) for a recognized value-taking option."""
    token = command[index]

    def separated(option):
        if index + 1 >= len(command) or command[index + 1] == "--":
            raise ValueError(f"Cargo option {option} requires a value")
        return option, command[index + 1], 2

    if token.startswith("--"):
        option, equals, value = token.partition("=")
        if option in global_options_with_values:
            return (option, value, 1) if equals else separated(option)
    elif token.startswith("-"):
        for offset, short in enumerate(token[1:], start=1):
            option = f"-{short}"
            if option in global_options_with_values:
                attached = token[offset + 1:]
                return (option, attached.removeprefix("="), 1) if attached else separated(option)
            if short not in short_flags:
                break
    return None


def cargo_short_release(token: str) -> bool:
    """Detect -r before a value-taking or unknown flag in a Cargo short cluster."""
    if not token.startswith("-") or token.startswith("--"):
        return False
    for short in token[1:]:
        if short == "r":
            return True
        if short not in "qvhVln":
            break
    return False


def cargo_build_option(command, index, *, additional_options=()):
    """Return (option, value, width) for a recognized value-taking Cargo option."""
    return _cargo_global_option(
        command, index, _CARGO_BUILD_OPTIONS_WITH_VALUES | {"-C", "-m", "-j"} | set(additional_options),
        short_flags="qvrhVln",
    )


def _direct_cargo_subcommand_index(
    command,
    *,
    start_index: int = 1,
    global_options_with_values: set[str] | None = None,
) -> int | None:
    index = start_index
    if index == 1 and index < len(command) and command[index].startswith("+"):
        index += 1
    if global_options_with_values is None:
        global_options_with_values = _CARGO_GLOBAL_OPTIONS_WITH_VALUES
    while index < len(command):
        argument = command[index]
        if argument == "--":
            return None
        if not argument.startswith("-"):
            return index
        option = _cargo_global_option(command, index, global_options_with_values)
        index += option[2] if option is not None else 1
    return None


def _refuse_cargo_alias(alias, source):
    if alias == "clippy":
        raise ValueError(f"Cargo alias 'clippy' in {source} shadows the managed plugin; remove the alias")
    raise ValueError(f"Cargo alias {alias!r} in {source} overrides a managed shorthand; "
                     f"use 'cargo {_CARGO_SHORTHANDS[alias]}' explicitly or remove the alias")


def _config_jobs(value, cwd, *, reject_alias=None, optional=False):
    """Read jobs from CLI config and optionally refuse managed alias overrides."""
    def check_alias(data, source):
        aliases = data.get("alias", {})
        if not isinstance(aliases, dict):
            raise ValueError(f"invalid Cargo alias table in {source}")
        if reject_alias in aliases:
            _refuse_cargo_alias(reject_alias, source)

    def from_file(path, parents, *, optional=False):
        check_operation()
        identity = path.resolve()
        if identity in parents:
            raise ValueError(f"Cargo config include cycle at {path}")
        try:
            data = tomllib.loads(path.read_text(encoding="utf-8-sig"))
        except (FileNotFoundError, NotADirectoryError):
            if optional:
                return None
            raise
        if reject_alias is not None:
            check_alias(data, path)
        included_jobs = None
        include = data.get("include", [])
        if isinstance(include, str):  # Older Cargo's unstable config-include accepted a single path.
            include = [include]
        if not isinstance(include, list):
            raise ValueError(f"Cargo config include must be an array: {path}")
        for entry in include:
            if isinstance(entry, str):
                other, allow_missing = entry, False
            elif isinstance(entry, dict) and isinstance(entry.get("path"), str):
                other, allow_missing = entry["path"], entry.get("optional", False)
            else:
                raise ValueError(f"invalid Cargo config include entry in {path}")
            jobs = from_file(path.parent / other, (*parents, identity), optional=allow_missing)
            if jobs is not None:
                included_jobs = jobs
        build = data.get("build", {})
        return build.get("jobs", included_jobs) if isinstance(build, dict) else included_jobs

    if isinstance(value, Path) or "=" not in value:
        return from_file(cwd / value, (), optional=optional)
    data = tomllib.loads(value)
    if reject_alias is not None:
        check_alias(data, "--config")
        if data.get("include"):
            raise ValueError(f"cannot verify a Cargo include override before managed Cargo {reject_alias!r}")
    build = data.get("build", {})
    return build.get("jobs") if isinstance(build, dict) else None


_DIRECT_CARGO_SHORTHANDS = {"b": "build", "c": "check", "d": "doc"}
_CARGO_SHORTHANDS = {**_DIRECT_CARGO_SHORTHANDS, "r": "run", "t": "test", "rm": "remove"}
_DIRECT_CARGO_BUILDS = {"build", "check", "rustc", "clippy", "doc"}


def _windows_user_profile() -> Path:
    # Cargo uses the current Windows process token when USERPROFILE is missing.
    # Path.home() instead consults the Python process's environment, including
    # HOMEDRIVE/HOMEPATH, and would not faithfully model a supplied child env.
    get_profile = ctypes.WinDLL("userenv", use_last_error=True, winmode=0x800).GetUserProfileDirectoryW
    get_profile.argtypes = (w.HANDLE, w.LPWSTR, ctypes.POINTER(w.DWORD))
    get_profile.restype = w.BOOL
    profile = ctypes.create_unicode_buffer(32768)
    size = w.DWORD(len(profile))
    if not get_profile(w.HANDLE(-4), profile, ctypes.byref(size)):  # GetCurrentProcessToken()
        raise ctypes.WinError(ctypes.get_last_error())
    return Path(profile.value)


def cargo_home_path(env, cwd: Path) -> Path:
    """Cargo home for the actual launch environment and effective Cargo cwd."""
    if os.name == "nt":
        env = {key.upper(): value for key, value in env.items()}
    configured = env.get("CARGO_HOME")
    if configured:
        return cwd / Path(configured)
    if os.name == "nt":
        profile = env.get("USERPROFILE")
        home = Path(profile) if profile else _windows_user_profile()
    else:
        profile = env.get("HOME")
        home = Path(profile) if profile else Path.home()
    return cwd / home / ".cargo"


def _cargo_config_paths(env, cwd):
    """Cargo lookup order, from the working directory out to CARGO_HOME."""
    directories = [folder / ".cargo" for folder in (cwd, *cwd.parents)]
    directories.append(cargo_home_path(env, cwd))
    for folder in dict.fromkeys(Path(os.path.abspath(path)) for path in directories):
        legacy = folder / "config"
        # Cargo prefers the extensionless file when both names exist.
        yield legacy if legacy.is_file() else folder / "config.toml"


def _check_cargo_alias(alias, env, cwd):
    # Before rewriting a shorthand (or pinning Clippy), check the original
    # alias lookup context rather than silently discarding its arguments.
    env_key = f"CARGO_ALIAS_{alias.upper()}"
    if any(key.upper() == env_key for key in env):
        _refuse_cargo_alias(alias, env_key)
    for config in _cargo_config_paths(env, cwd):
        _config_jobs(config, cwd, reject_alias=alias, optional=True)


def _config_job_limit(configs, env, cwd, logical, *, explicit=False):
    configured = None
    for value in configs:  # Cargo merges CLI overrides left to right.
        jobs = _config_jobs(value, cwd)
        if jobs is not None:
            configured = jobs
    return _finish_config_job_limit(configured, env, cwd, logical, explicit=explicit)


def _finish_config_job_limit(configured, env, cwd, logical, *, explicit):
    # An ordinary file is Cargo's fallback: do not introduce a second cap
    # when the caller deliberately overrides it through Cargo's higher layers.
    # Already-supported CLI/env managed limits still combine conservatively.
    if configured is None and not explicit and not env.get("CARGO_BUILD_JOBS"):
        for path in _cargo_config_paths(env, cwd):
            configured = _config_jobs(path, cwd, optional=True)
            if configured is not None:
                break
    if configured is None:
        return None
    if type(configured) not in (int, str):
        raise ValueError("Cargo jobs must be an integer or 'default'")
    return _jobs_value(configured, logical)


def _check_budgeted_shorthands(command, env, cwd):
    """A lane pins known Cargo commands; an alias must not bypass their options."""
    start = _cargo_program_index(command)
    if start is None:
        return
    cargo = command[start:]
    end = _direct_cargo_subcommand_index(cargo)
    if end is None:
        return
    name = cargo[end]
    if name not in _CARGO_SHORTHANDS:
        return
    cwd = Path.cwd() / cwd
    config_overrides = []
    i = 2 if cargo[1].startswith("+") else 1
    while i < end:
        parsed = _cargo_global_option(cargo, i, _CARGO_GLOBAL_OPTIONS_WITH_VALUES)
        if parsed is None:
            i += 1
            continue
        option, value, width = parsed
        if option == "-C":
            cwd /= value
        elif option == "--config":
            config_overrides.append(value)
        i += width
    cwd = Path(os.path.abspath(cwd))
    _check_cargo_alias(name, env, cwd)
    for value in config_overrides:
        _config_jobs(value, cwd, reject_alias=name)


def _cargo_budget_request(command, env, cwd):
    """Collect requested limits and locate the Cargo option insertion point."""
    result = list(command)
    logical = host_logical_processor_count() or 1
    requested = _environment_job_limit(env, logical)
    explicit_jobs = False

    def cap_at(value):
        nonlocal requested
        limit = _jobs_value(value, logical)
        requested = limit if requested is None else min(requested, limit)

    if not result or Path(result[0]).stem.casefold() != "cargo":
        raise ValueError("managed direct compilation requires a Cargo executable")
    index = _direct_cargo_subcommand_index(result)
    if index is None:
        raise ValueError("managed Cargo resources require an explicit compilation subcommand")
    name = result[index]
    subcommand = _DIRECT_CARGO_SHORTHANDS.get(name, name)
    reject_alias = name if name in _DIRECT_CARGO_SHORTHANDS or name == "clippy" else None
    if subcommand not in _DIRECT_CARGO_BUILDS:
        raise ValueError(f"managed Cargo resources cannot bound {result[index]!r}; select a direct Cargo compilation")

    rebuilt = result[:1]
    configs = []
    if result[1].startswith("+"):
        rebuilt.append(result[1])
    cargo_cwd = Path.cwd() / cwd

    def collect(first, end, *, global_options):
        nonlocal cargo_cwd, explicit_jobs
        i = first
        while i < end:
            option_start = i
            token = result[i]
            if token == "--":
                rebuilt.extend(result[i:end])
                break
            i += 1
            if token.startswith("--"):
                flag, equals, value = token.partition("=")
                if flag in {"--color", "--config", "--jobs", "--package", "--features",
                            "--target", "--profile", "--target-dir", "--message-format",
                            "--manifest-path", "--bin", "--example", "--test", "--bench",
                            "--exclude", "--crate-type", "--print", "--artifact-dir", "--out-dir"}:
                    if not equals:
                        if i == end or result[i] == "--":
                            raise ValueError(f"{flag} requires a Cargo option value")
                        value = result[i]
                        i += 1
                    if flag == "--jobs" and not global_options:
                        explicit_jobs = True
                        cap_at(value)
                        continue
                    if flag == "--config":
                        configs.append((value, global_options))
                    rebuilt.extend(result[option_start:i])
                    continue
            elif token.startswith("-"):
                for j, short in enumerate(token[1:], start=1):
                    if short in "CFjpZ":
                        attached = token[j + 1:]
                        if not attached and (i == end or result[i] == "--"):
                            raise ValueError(f"-{short} requires a Cargo option value")
                        value = attached.removeprefix("=") if attached else result[i]
                        if not attached:
                            i += 1
                        if short == "j" and not global_options:
                            explicit_jobs = True
                            cap_at(value)
                            if j > 1:
                                rebuilt.append(token[:j])  # Keep switches before j, e.g. -qj2.
                        else:
                            if short == "C" and global_options:
                                cargo_cwd /= value
                            rebuilt.extend(result[option_start:i])
                        break
                    if short not in "hqrvV":
                        rebuilt.append(token)  # Unknown option: leave validation to Cargo.
                        break
                else:
                    rebuilt.append(token)
                continue
            rebuilt.append(token)

    collect(len(rebuilt), index, global_options=True)
    rebuilt.append(subcommand)
    insert_at = len(rebuilt)
    collect(index + 1, len(result), global_options=False)
    if reject_alias is not None:
        _check_cargo_alias(reject_alias, env, Path(os.path.abspath(cargo_cwd)))
    configured = None
    for config, before_subcommand in configs:  # Cargo merges overrides left to right.
        value = _config_jobs(config, cargo_cwd, reject_alias=reject_alias if before_subcommand else None)
        if value is not None:
            configured = value
    config_limit = _finish_config_job_limit(configured, env, cargo_cwd, logical, explicit=explicit_jobs)
    if config_limit is not None:
        requested = config_limit if requested is None else min(requested, config_limit)
    return rebuilt, insert_at, requested


def _apply_job_budget(request, jobs):
    command, insert_at, requested = request
    if requested is not None:
        jobs = min(jobs, requested)
    # --jobs outranks even --config. Keep config tokens for their other
    # settings and never touch Cargo's forwarded arguments after --.
    command = [*command[:insert_at], f"--jobs={jobs}", *command[insert_at:]]
    return command, jobs


class BuildResourcesBusy(RuntimeError):
    pass


class LaneClassCapacityError(ValueError):
    """The selected cache class cannot fit even one job on this host."""

    def __init__(self, cold, detail):
        self.cold = cold
        super().__init__(f"impossible Cargo resource request: {detail}")


class ResourceFinalizationError(RuntimeError):
    """Compilation status is known separately from mandatory finalization."""


def _publication_error(record, label, path, error):
    detail = f"{type(error).__name__}: {error}"
    record["publicationError"] = detail
    with contextlib.suppress(Exception):  # Even broken stderr is secondary.
        print(f"could not publish {label} to {path}: {detail}", file=sys.stderr)


class BuildLease:
    PROGRESS_SECONDS = 60.0
    RETAINED_SAMPLES = 240  # Two minutes at the normal 0.5 s sampling cadence.

    def __init__(self, env, cold, record, *, cwd=None):
        self.api = WindowsResources()
        self.env, self.cold, self.record = env, cold, record
        self.cwd = Path.cwd() / (cwd or Path.cwd())
        self.root = resource_root(env)
        _safe_directory(self.root)
        self.policy = policy(env, record=record)
        self.token = uuid.uuid4().hex
        self.path = self.root / (self.token + ".json")
        self.job_name = "Global\\CodexCargoResource-" + self.token
        self.handle = None
        self.job = None
        self.paging = None
        self.system_cpu = None
        self.last_poll = float("-inf")
        self.started_at = None
        self.rows = deque(maxlen=self.RETAINED_SAMPLES)
        self.sample_count = 0
        self.first_sample = self.cap_violation = None
        self.peak_commit = self.minimum_physical = None
        self.active_cache = {}
        self.pool_poll_count = 0
        self.pool_poll_hold = 0.0
        self.pool_poll_scan = 0.0
        self.budget_configs = {}
        self.wait_started = None
        self.wait_reasons = set()
        self.progress_reported_at = None
        self.coordination_reported_at = float("-inf")
        self.finished = False
        self.diagnostic_retention = None  # Exposed only after exclusive receipt publication.
        self.receipt_path = self.root / "receipts" / (self.token + ".json")
        self.record["receiptPath"] = str(self.receipt_path)
        self.waiter_path = None  # Named on first refusal; a pruned ticket keeps its place.
        self.waiter_cold = None  # The registered ticket's cold value; None while no ticket exists.
        self.waiter_cleanup_at = float("-inf")
        self.waiter_job_limit = None
        self.retry_blockers = ()
        self.cpu_reading = None

    def _idle_processors(self, memory):
        """Idle logical processors since this lease's previous memory snapshot."""
        reading = (memory.get("systemCpuIdle100ns"), memory.get("systemCpuTotal100ns"))
        if None in reading:
            return None  # Not host-wide on this machine: keep the even split.
        idle = idle_processors(self.cpu_reading, reading, host_logical_processor_count() or 1)
        if self.cpu_reading is None or reading[1] > self.cpu_reading[1]:
            self.cpu_reading = reading
        return idle

    def _pool_can_use_idle(self, ordered):
        """An unlocked upper-bound hint for the first idle-capacity reading."""
        if self.api.processor_groups != 1 or (self.api.host_processor_count or 1) < 4:
            return False
        # With up to one row ahead the even split already grants at least
        # the full idle bonus. A refused FIFO contender can add a row.
        owns_idle_policy = self.policy["cpuPercent"] == 100
        if not owns_idle_policy and not ordered:
            return False
        try:
            active = sum(1 for _ in islice(self.root.glob("*.json"), 2))
            if owns_idle_policy and active == 2:
                return True
            if not ordered:
                return False
            needed = (2 if owns_idle_policy else 3) - active
            with os.scandir(self.root / "waiters") as entries:
                candidates = (e for e in entries if _WAITER_NAME.fullmatch(e.name))
                return sum(1 for _ in islice(candidates, needed)) == needed
        except FileNotFoundError:
            return False
        except OSError:
            return True

    def acquire(self, *, wait=True, direct_request=None):
        # KDA's existing explicit opt-out only applies to its direct adapter;
        # managed KD4 lanes still always honor earlier admissible waiters.
        ordered = direct_request is None or self.env.get(PREFIX + "FIFO", "on").strip().casefold() not in {
            "off", "0", "false", "no",
        }
        if self.wait_started is None:
            self.wait_started = time.perf_counter()
            if self._pool_can_use_idle(ordered):
                with contextlib.suppress(OSError):
                    self._idle_processors(self.api.snapshot())
                if self.cpu_reading is not None:
                    check_operation()
                    time.sleep(0.1)
        started = self.wait_started
        reasons = self.wait_reasons
        logical = self.api.host_processor_count or 1
        if direct_request is None:
            # Resolve file inputs outside coordination, once per admission probe.
            self.budget_configs.clear()
            _, job_limit = budget_command(self.record["command"], logical, self.env,
                                          cwd=self.cwd, config_cache=self.budget_configs)
        else:
            _, job_limit = _apply_job_budget(direct_request, logical)
        while True:
            check_operation()
            coordination = contextlib.ExitStack()
            try:
                coordination.enter_context(self.api.coordination(self.root, on_wait=self._heartbeat_waiter))
            except ResourceCoordinationTimeout as busy:
                # A holder stalled past the grace: a refused pass, retried like
                # the others (bounded by check_operation or the caller).
                reasons.add("coordination_lock_busy")
                self.retry_blockers = ()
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
                rows, reclaimed = _active(self.api, self.root)
                memory = self.api.snapshot()
                minimum = self.policy["coldBaseBytes" if self.cold else "warmBaseBytes"] + self.policy["memoryPerJobBytes"]
                physical_required = minimum + self.policy["physicalReserveBytes"]
                if physical_required > memory["physicalBytes"]:
                    # CommitLimit can grow with the paging file; it is not a
                    # safe impossibility bound. Live shortages still queue.
                    base_setting = "COLD_BASE_MIB" if self.cold else "WARM_BASE_MIB"
                    detail = (f"{PREFIX}{base_setting} + {PREFIX}MEMORY_PER_JOB_MIB + "
                              f"{PREFIX}PHYSICAL_RESERVE_MIB requires {physical_required} bytes; "
                              f"host physical capacity is {memory['physicalBytes']} bytes")
                    if reclaimed:
                        _rebalance(self.api, rows)
                    self.record.update(
                        status="failed", laneClassCapacityError=detail,
                        resourceWaitMs=(time.perf_counter() - started) * 1000,
                        waitReasons=sorted(reasons),
                    )
                    # This is not transient contention and must not enqueue a
                    # permanently ineligible waiter. The lane owner may select
                    # another class or surface this refusal.
                    self.retry_blockers = ()
                    raise LaneClassCapacityError(self.cold, detail)
                idle = self._idle_processors(memory)
                future = settled = 0
                wall = time.time()
                for row in rows:
                    with self.api.job(row["jobName"]) as job:
                        used = self.api.job_memory(job) if job else 0
                    unclaimed = max(0, row["reservedBytes"] - used)
                    future += unclaimed
                    settled += _settled(unclaimed, row, wall)
                reason, jobs, base, available = _admission(self.policy, self.cold, rows, memory, future, settled, idle)
                ahead = []
                own_name = self.waiter_path.name if self.waiter_path is not None else None
                reserved = 0
                if ordered and reason is None:
                    for waiter in _waiters(self.root, own_name):
                        verdict, granted, start, _ = _admission(
                            waiter["policy"], waiter["cold"], rows + ahead, memory, future + reserved, settled, idle)
                        if verdict is None:
                            ahead.append(waiter)
                            granted = min(granted, waiter.get("jobLimit", granted))
                            reserved += start + granted * waiter["policy"]["memoryPerJobBytes"]
                elif time.perf_counter() - self.waiter_cleanup_at >= WAITER_PRUNE_SECONDS:
                    # Adding older contenders cannot lift an existing refusal.
                    # Keep stale-ticket reclamation without simulating admissions.
                    _waiters(self.root, own_name, prune_only=True)
                    self.waiter_cleanup_at = time.perf_counter()
                if ahead and reason is None:
                    queued, granted, _, _ = _admission(
                        self.policy, self.cold, rows + ahead, memory, future + reserved, settled, idle)
                    if queued is None:
                        jobs = granted  # Leave the admissible older waiters their reservations.
                    else:
                        reason = "earlier_waiter"
                if reason is None:
                    if direct_request is not None:
                        self.command, jobs = _apply_job_budget(direct_request, jobs)
                        self.record["requestedAtAdmissionJobs"] = direct_request[2]
                    else:
                        self.command, jobs = budget_command(self.record["command"], jobs, self.env,
                                                            cwd=self.cwd, config_cache=self.budget_configs)
                    self.row = {"schemaVersion": 1, "jobName": self.job_name, "pid": os.getpid(),
                                "cold": self.cold, "jobs": jobs, "policy": self.policy,
                                "policySource": self.record["policySource"],
                                "reservedBytes": base + jobs * self.policy["memoryPerJobBytes"],
                                "admittedAt": wall, "cleanupPending": True}
                    self.handle = self.api.exclusive(self.path.with_suffix(".lock"))
                    if self.handle is None:
                        raise RuntimeError("new resource lease unexpectedly exists")
                    self.row["bootId"] = _boot_id()
                    write_json_atomic(self.path, self.row, exclusive=True)
                    self._dequeue()
                    _rebalance(self.api, rows + [self.row])
                    self.record.update(status="admitted", jobs=jobs, cold=self.cold,
                        policy=self.policy, admissionMemory=memory, reservedBytes=self.row["reservedBytes"],
                        resourceWaitMs=(time.perf_counter() - started) * 1000,
                        waitReasons=sorted(reasons), activeAtAdmission=len(rows) + 1)
                    return True
                if reclaimed:
                    _rebalance(self.api, rows)
                if ordered:
                    self._enqueue(job_limit)
                self.retry_blockers = tuple(self.root / (row["jobName"].rsplit("-", 1)[1] + ".json")
                                            for row in rows)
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
            self.wait_for_retry()

    def wait_for_retry(self):
        """Notice a release cheaply; take a fresh admission pass on wake."""
        # No lane or pool lock is held here. The existence check is only a
        # wake-up hint, not admission; missing/deferred notification and memory
        # pressure changes still get a fresh pass at the bounded fallback.
        if not self.retry_blockers:
            time.sleep(0.25)
            return
        deadline = time.monotonic() + 0.25
        while True:
            check_operation()
            for path in self.retry_blockers:
                try:
                    path.stat()
                except FileNotFoundError:
                    return
                except OSError:
                    pass
            remaining = deadline - time.monotonic()
            if remaining <= 0:
                return
            time.sleep(min(0.02, remaining))

    def _enqueue(self, job_limit):
        """Register or refresh this request's arrival ticket; under coordination."""
        if self.waiter_path is None:
            try:
                self.waiter_path = _arrival_ticket(self.root / "waiters", self.token)
            except (OSError, ValueError) as error:
                self.record["waiterError"] = f"{type(error).__name__}: {error}"
                return
        cold = bool(self.cold)
        if self.waiter_cold == cold and self.waiter_job_limit == job_limit:
            try:
                os.utime(self.waiter_path)
                return
            except FileNotFoundError:
                pass  # Pruned while away (e.g. lane-blocked): re-register in the same place.
            except OSError as error:
                self.record["waiterError"] = f"{type(error).__name__}: {error}"
                return
        try:
            self.waiter_path.write_text(json.dumps({"schemaVersion": 1, "pid": os.getpid(), "cold": cold,
                                                    "policy": self.policy, "jobLimit": job_limit}),
                                        encoding="utf-8")
            self.waiter_cold = cold
            self.waiter_job_limit = job_limit
        except (OSError, ValueError) as error:
            # Without a ticket this request is simply unordered, as before.
            self.record["waiterError"] = f"{type(error).__name__}: {error}"

    def _heartbeat_waiter(self):
        # Only renew our published ticket; never create or rewrite a ticket
        # outside coordination. Abandoned tickets still expire on schedule.
        if self.waiter_cold is not None:
            try:
                os.utime(self.waiter_path)
            except FileNotFoundError:
                pass
            except OSError as error:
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
        # The process is still suspended. A coordination timeout is not
        # permission to run a job that never received its CPU ceiling.
        with self.api.coordination(self.root):
            rows, _ = _active(self.api, self.root)
            if not any(row["jobName"] == self.job_name for row in rows):
                raise RuntimeError("admitted Cargo resource lease disappeared before job resume")
            _rebalance(self.api, rows, observed_job=(self.job_name, job.handle))
            rate = _pool_rate(rows)
        self.record["hostLogicalProcessorCount"] = self.api.host_processor_count
        self.last_poll = time.perf_counter()
        try:
            self.paging = PagingCounters()
            self.system_cpu = SystemCpuCounters(self.api)
        except OSError as error:
            self.record["measurementError"] = f"{type(error).__name__}: {error}"
        self._measure(rows, rate)

    def poll(self, *, terminal=None, stopped_at=None):
        scheduled_at = time.perf_counter()
        if not self.job or (terminal is None and scheduled_at - self.last_poll < 0.5):
            return
        self.last_poll = scheduled_at
        try:
            # Lifecycle updates have priority over diagnostic observations.
            with self.api.coordination(self.root, timeout=0):
                entered = time.perf_counter()
                self.pool_poll_count += 1
                try:
                    try:
                        rows, reclaimed = _active(self.api, self.root, cache=self.active_cache)
                    finally:
                        self.pool_poll_scan += time.perf_counter() - entered
                    rate, query_error = None, None
                    try:
                        rate = self.api.cpu_rate(self.job.handle)
                    except OSError as error:
                        query_error = str(error)
                    expected = _pool_rate(rows) if rows else None
                    cap_check = None
                    if rows and (reclaimed or rate != expected):
                        violation = query_error is None and (rate is None or rate > expected)
                        cap_check = {
                            "elapsedSeconds": scheduled_at - self.started_at,
                            "activeBuilds": len(rows), "expectedCpuRate": expected, "observedCpuRate": rate,
                            "reason": ("query_failed" if query_error is not None else
                                       "missing_cap" if rate is None else
                                       "above_cap" if rate > expected else
                                       "below_cap" if rate < expected else "membership_reclaimed"),
                            "repairStatus": "attempted",
                        }
                        if query_error is not None:
                            cap_check["queryError"] = query_error
                        if violation:
                            self.record.setdefault("firstCpuCapViolation", cap_check)
                        try:
                            _rebalance(self.api, rows, observed_job=(self.job_name, self.job.handle))
                            rate = self.api.cpu_rate(self.job.handle)
                        except OSError as error:
                            cap_check.update(repairStatus="failed", repairError=str(error))
                            self.record.setdefault("firstCpuCapRepairError", cap_check)
                            raise
                        cap_check.update(repairStatus="repaired" if rate == expected else "mismatch",
                                         repairedCpuRate=rate)
                        self.record.setdefault("firstCpuCapRepair", cap_check)
                finally:
                    self.pool_poll_hold += time.perf_counter() - entered
        except ResourceCoordinationTimeout:
            self.record["coordinationSkips"] = self.record.get("coordinationSkips", 0) + 1
            return
        except ResourceStateError as error:
            self.record["poolObservationError"] = str(error)
            rows, rate, cap_check = None, None, None
        self._measure(rows, rate, job=terminal, observed_at=stopped_at, cap_check=cap_check)

    def _measure(self, rows, rate, *, job=None, observed_at=None, cap_check=None):
        try:
            if job is None:
                job = self.job.build_resource_receipt()
                observed_at = time.perf_counter()
            system = self.api.snapshot()
            previous = self.rows[-1] if self.rows else None
            percent = self.system_cpu.sample(system, previous["system"] if previous else None) if self.system_cpu else None
            sample = {"elapsedSeconds": observed_at - self.started_at, "activeBuilds": len(rows) if rows is not None else None,
                      "cpuRate": rate, "job": job, "system": system,
                      "paging": self.paging.sample() if self.paging else {"error": "not initialized"}}
            if previous is not None:
                elapsed = sample["elapsedSeconds"] - previous["elapsedSeconds"]
                host_count = self.api.host_processor_count
                sample["buildCpuPercentOfHost"] = 100 * (
                    job["totalCpuSeconds"] - previous["job"]["totalCpuSeconds"]
                ) / (elapsed * host_count) if elapsed > 0 and host_count else None
                sample["systemCpuPercent"] = percent
            else:
                self.first_sample = sample
            if cap_check is not None:
                sample["cpuCapCheck"] = cap_check
            if self.cap_violation is None and (
                (cap_check and cap_check["reason"] in {"above_cap", "missing_cap"})
                or (rows and rate is not None and rate > _pool_rate(rows))
            ):
                self.cap_violation = self.sample_count, sample
            self.rows.append(sample)
            self.sample_count += 1
            commit, physical = system["commitBytes"], system["availablePhysicalBytes"]
            self.peak_commit = commit if self.peak_commit is None else max(self.peak_commit, commit)
            self.minimum_physical = physical if self.minimum_physical is None else min(self.minimum_physical, physical)
        except OSError as error:
            self.record.setdefault("measurementError", f"{type(error).__name__}: {error}")

    def stopped(self, job):
        # Preserve tree accounting even if the optional final system sample
        # cannot get coordination. Don't query the same counters twice.
        try:
            terminal = job.build_resource_receipt()
            observed_at = time.perf_counter()
            elapsed = observed_at - self.started_at if self.started_at is not None else 0
            host_count = self.api.host_processor_count
            self.record.update(terminal=terminal, compileTreeMs=elapsed * 1000,
                averageCpuPercentOfHost=100 * terminal["totalCpuSeconds"] / (elapsed * host_count)
                if elapsed > 0 and host_count else None)
            if self.started_at is not None:
                self.poll(terminal=terminal, stopped_at=observed_at)
        except Exception as error:
            self.record.setdefault("measurementError", f"{type(error).__name__}: {error}")
        finally:
            if self.paging:
                self.paging.close()
            if self.system_cpu:
                self.system_cpu.close()
            self.job = None

    def _close_lease_handle(self):
        handle, self.handle = self.handle, None
        if not self.api.api.CloseHandle(handle):
            raise ctypes.WinError(ctypes.get_last_error())

    def release(self, quarantined=False):
        if self.handle is None:
            self.record["leaseReleaseStatus"] = "not_acquired"
            return False
        try:
            with self.api.coordination(self.root, cancellable=False):
                if quarantined:
                    write_json_atomic(self.path, {**self.row, "quarantined": True})
                else:
                    self.path.unlink(missing_ok=True)
                self._close_lease_handle()
                if not quarantined:
                    self.path.with_suffix(".lock").unlink(missing_ok=True)
                    try:
                        rows, _ = _active(self.api, self.root)
                    except ResourceStateError as error:
                        self.record["poolObservationError"] = str(error)
                    else:
                        _rebalance(self.api, rows)
                self.record["leaseReleaseStatus"] = "quarantined" if quarantined else "released"
                return not quarantined
        except ResourceCoordinationTimeout:
            release_status = "unconfirmed"
            if self.path.exists():
                # The row starts protected. Keep the lease lock while publishing
                # either the explicit quarantine or proof of ordinary settlement.
                # A failed write cannot make an unconfirmed lease reclaimable.
                update = {"quarantined": True} if quarantined else {"cleanupPending": False}
                write_json_atomic(self.path, {**self.row, **update})
                if quarantined:
                    self.record["quarantineWrittenWithoutCoordination"] = True
                    release_status = "quarantined"
                else:
                    self.record["releaseDeferred"] = True
                    release_status = "deferred"
            self._close_lease_handle()
            self.record["leaseReleaseStatus"] = release_status
            return False
        finally:
            if self.handle is not None:
                # Here another release step has already raised. Keep it primary.
                try:
                    self._close_lease_handle()
                except OSError as error:
                    self.record.setdefault("finalizationErrors", []).append(
                        f"resource lease handle close also failed: {error}",
                    )

    def finish(self, quarantined=False, *, completed_child=None):
        if self.finished:
            return
        # Lease finalization is single-owner even if its receipt write fails.
        self.finished = True
        record = self.record
        settlement_error = None
        lease_released = False

        def release():
            nonlocal lease_released
            try:
                lease_released = self.release(quarantined=quarantined)
            except Exception:
                record["leaseReleaseStatus"] = "failed"
                raise

        for label, settle in (("arrival-ticket withdrawal", self._withdraw),
                              ("resource lease release", release)):
            try:
                settle()
            except Exception as error:
                detail = f"{label}: {type(error).__name__}: {error}"
                record.setdefault("finalizationErrors", []).append(detail)
                settlement_error = settlement_error or error
        record["finalizationStatus"] = "failed" if settlement_error else "complete"
        if settlement_error is not None:
            record["status"] = "failed"
        recent_start = self.sample_count - len(self.rows)
        samples = [self.first_sample] if recent_start else []
        if self.cap_violation is not None and 0 < self.cap_violation[0] < recent_start:
            samples.append(self.cap_violation[1])
        samples.extend(self.rows)
        record.update(samples=samples, sampleCount=self.sample_count,
                      samplesOmitted=self.sample_count - len(samples),
                      poolPoll={"lockAcquisitions": self.pool_poll_count,
                                "observationMs": self.pool_poll_scan * 1000,
                                "lockHoldMs": self.pool_poll_hold * 1000})
        record["measurementScope"] = {
            "jobPeaks": "kernel lifetime committed-memory peaks; not resident working set or pagefile I/O",
            "systemMemory": "0.5s samples; aggregates use all observations, not lifetime peaks",
            "samples": "recent observations plus first and first shared CPU cap violation, if any",
            "buildCpu": "owning job lifetime CPU time divided by elapsed time and active host logical processor count",
            "systemCpu": "whole-host interval utilization; unavailable when host-wide counters cannot be read",
            "paging": "PDH system-wide physical page input/output rates; not attributable to this build",
            "pageFaults": "job faults include soft faults; not a hard-paging count",
            "resourceWait": "elapsed resource admission interval, including retried lane probes",
        }
        if self.rows:
            record["sampledPeakSystemCommitBytes"] = self.peak_commit
            record["sampledMinimumAvailablePhysicalBytes"] = self.minimum_physical
        retention = None
        if (completed_child is not None and lease_released and settlement_error is None
                and self.waiter_cold is None and not record.get("releaseDeferred")):
            with contextlib.suppress(CancelledError, TimeoutError):
                check_operation()
                retention = {
                    "version": 1,
                    "completedUnixSeconds": time.time_ns() // 1_000_000_000,
                }
        try:
            record["receiptStatus"] = "published"
            payload = record if retention is None else {**record, "diagnosticRetention": retention}
            write_json_atomic(self.receipt_path, payload, exclusive=True)
            self.diagnostic_retention = retention
        except Exception as error:
            # Publication is distinct from the child exit and lease settlement.
            detail = f"{type(error).__name__}: {error}"
            record.update(status="failed", receiptStatus="failed", receiptError=detail,
                          finalizationStatus="failed")
            _publication_error(record, "Cargo resource receipt", self.receipt_path, error)
            if settlement_error is None:
                raise ResourceFinalizationError(
                    f"mandatory Cargo resource receipt not published: {self.receipt_path}; "
                    f"child exit={record.get('cargoExitCode')}: {detail}"
                ) from error
            record["finalizationErrors"].append(f"resource receipt publication: {detail}")
        if settlement_error is not None:
            raise ResourceFinalizationError("; ".join(record["finalizationErrors"])) from settlement_error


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


def run_build(command, *, cold=True, resource_record=None, lane_wait_ms=0.0, lease=None, wait=True,
              direct_cargo=False, observe_output=None, after_output=None, before_resume=None, **kwargs):
    """Own one compilation; nested wrappers share the owning lease.

    The direct adapter supplies Cargo's strict argv and CLI-config contract.
    Output observers run in the owner; terminal observation precedes lease release.
    A before_resume callback runs after Job setup and before the child can mutate outputs.
    """
    if os.name != "nt":
        raise ValueError("adaptive build resources require Windows")
    inherited_env = kwargs.pop("env", None)
    env = dict(os.environ if inherited_env is None else inherited_env)
    record = resource_record if resource_record is not None else {}
    record.update(schemaVersion=1, command=list(command), laneWaitMs=lane_wait_ms,
                  status="pending", samples=[], startedUtc=time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()))
    cwd = kwargs.get("cwd") or Path.cwd()

    def direct_request():
        # Resolve user config outside the shared coordination lock.
        return _cargo_budget_request(command, env, cwd)

    def observe_result(result):
        record.update(cargoExitCode=result.returncode, exitCode=result.returncode)
        if after_output is not None:
            try:
                after_output(result)
            except Exception as error:
                if result.returncode == 0:
                    raise
                detail = f"{type(error).__name__}: {error}"
                record["outputObservationError"] = detail
                with contextlib.suppress(Exception):
                    print(f"Cargo output finalization also failed: {detail}", file=sys.stderr)

    def retain_process_failure(error):
        code = getattr(error, "returncode", None)
        if code is not None:
            record.update(cargoExitCode=code, exitCode=code)
        previous = getattr(error, "primary_error", None)
        if previous is not None:
            record["primaryProcessError"] = f"{type(previous).__name__}: {previous}"
        if notes := getattr(error, "__notes__", None):
            record["processErrorNotes"] = list(notes)

    def apply_priority(adjusted):
        kwargs["creationflags"] = compiler_creation_flags(
            adjusted, _direct_cargo_subcommand_index, kwargs.get("creationflags", 0),
        )

    inherited = _inherited_lease(env) if lease is None else None
    if inherited is not None:
        if direct_cargo:
            request = direct_request()
            adjusted, jobs = _apply_job_budget(request, inherited["jobs"])
            record["requestedJobs"] = request[2]
        else:
            _check_budgeted_shorthands(command, env, cwd)
            adjusted, jobs = budget_command(command, inherited["jobs"], env, cwd=cwd)
        record.update(status="inherited", jobs=jobs, executedJobs=jobs,
                      parentJob=inherited["jobName"], executedCommand=adjusted)
        if "policySource" in inherited:
            record["policySource"] = inherited["policySource"]
        if before_resume is not None:
            kwargs["on_job_ready"] = lambda job: before_resume()
        apply_priority(adjusted)
        if observe_output is not None:
            kwargs["on_poll"] = observe_output
        try:
            result = run_owned(adjusted, env={**env, "CARGO_BUILD_JOBS": str(jobs)}, **kwargs)
            observe_result(result)
        except BaseException as error:
            retain_process_failure(error)
            raise
        return result
    lease = lease if lease is not None else BuildLease(env, cold, record, cwd=cwd)
    check = kwargs.pop("check", False)
    checked_child = None

    try:
        if lease.handle is None:
            acquire_options = {"direct_request": direct_request()} if direct_cargo else {}
            if not lease.acquire(wait=wait, **acquire_options):
                raise BuildResourcesBusy("global Cargo resources are busy; command was not executed")
        # Admission may precede target-dir/message-format insertion by the lane
        # owner. Reapply the selected job cap to the final, owned command.
        jobs = record["jobs"]
        if direct_cargo:
            # Config can change while queued. Tighten execution without changing
            # the admitted reservation and retain both counts in the receipt.
            request = direct_request()
            lease.command, jobs = _apply_job_budget(request, jobs)
            record["requestedJobs"] = request[2]
        else:
            _check_budgeted_shorthands(command, env, cwd)
            lease.command, jobs = budget_command(command, jobs, env, cwd=cwd)
        record["executedJobs"] = jobs
        env.update({PREFIX + "LEASE": lease.token, PREFIX + "RESOURCE_ROOT": str(lease.root),
                    "CARGO_BUILD_JOBS": str(jobs)})
        record["executedCommand"] = lease.command
        print(f"Cargo resource budget: jobs={jobs}, cold={lease.cold}; {lease.receipt_path}", file=sys.stderr)
        apply_priority(lease.command)

        def poll():
            lease.poll()
            observe_output()

        def prepare_cargo_child(job):
            lease.ready(job)
            if before_resume is not None:
                before_resume()

        if kwargs.get("preserve_descendants_on_success"):
            # This mode can disable kill-on-close. Fence it before spawning.
            with lease.api.coordination(lease.root):
                lease.row["preserveDescendants"] = True
                write_json_atomic(lease.path, lease.row)
        result = run_owned(lease.command, env=env, job_name=lease.job_name,
                           on_job_ready=prepare_cargo_child, on_job_stopped=lease.stopped,
                           on_poll=lease.poll if observe_output is None else poll, **kwargs)
        # A returned result proves actual exit and Job cleanup. Do not infer it
        # from exception return codes (including process setup/cleanup failures).
        completed_child = None
        if (not kwargs.get("preserve_descendants_on_success")
                and (result.returncode & 0xFFFFFFFF) != 0xC000013A):  # Windows Ctrl+C exit.
            completed_child = (env, cwd)
        if check and result.returncode:
            checked_child = completed_child
            result.check_returncode()  # Keep checked failures ahead of output observers.
        observe_result(result)
        if record.get("outputObservationError"):
            completed_child = None
        record.update(status="complete" if result.returncode == 0 else "failed")
    except BaseException as error:
        quarantine = isinstance(error, CleanupFailed)
        retain_process_failure(error)
        record.update(status="busy" if isinstance(error, BuildResourcesBusy) else "failed",
                      error=f"{type(error).__name__}: {error}")
        try:
            lease.finish(quarantined=quarantine, completed_child=(
                checked_child if isinstance(error, subprocess.CalledProcessError) else None
            ))
        except Exception as secondary:
            error.add_note(f"Cargo lease finalization also failed: {secondary}")
        raise
    else:
        try:
            lease.finish(completed_child=completed_child)
        except ResourceFinalizationError as error:
            if result.returncode == 0:
                raise
            with contextlib.suppress(Exception):
                print(f"Cargo lease finalization also failed after exit {result.returncode}: {error}",
                      file=sys.stderr)
        return result
