"""Windows managed-build admission. Lane custody remains with the lane owner.

Cargo jobs are selected once. Named owning jobs enforce a shared, adaptive CPU
ceiling for whole trees; physical/commit admission is predictive, not an OOM
guarantee. No daemon, machine setup, or hard memory limits.
Refused requests that fit are admitted in arrival order (see _waiters).
"""
from __future__ import annotations

from collections import deque
import contextlib
import ctypes
from ctypes import wintypes as w
from functools import lru_cache
from functools import cached_property
import json
import os
import re
from pathlib import Path
import sys
import time
import tomllib
import uuid

from scripts import build_checkout_root
from scripts.build.managed_cargo.paths import REPO_ROOT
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
    pool of the checkout it belongs to and reads the settings beside that
    checkout; the worktree has neither an untracked settings file nor a pool
    of its own.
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


def _pool_owner():
    return _main_checkout(build_checkout_root(REPO_ROOT))


def resource_root(env):
    if PREFIX + "RESOURCE_ROOT" in env:
        path = Path(env[PREFIX + "RESOURCE_ROOT"])
        if not path.is_absolute():
            raise ValueError(f"{PREFIX}RESOURCE_ROOT must be an absolute path: {path}")
        return Path(os.path.abspath(path))
    owner = _pool_owner()
    kdr = owner if owner.name.casefold() == "kdr" else owner.parent / "KDR"
    current = kdr / ".local/builds/resources"
    previous = kdr / ".builds/resources"
    obsolete = kdr / ".local/benchmarks/builds"
    if obsolete.exists():
        raise ValueError(f"managed build storage must be moved from {obsolete} to {current.parent}; refusing a second resource pool")
    if previous.exists():
        if not current.exists():
            return previous.absolute()  # Existing pool is authoritative until relocation.
        if not previous.samefile(current):
            raise ValueError("separate legacy and current Cargo resource pools exist; refusing split admission")
    return current.absolute()


def shared_defaults():
    """Pool defaults for KD4, KDR and KDA: KD4's scripts/build/build-resources.toml."""
    owner = _pool_owner()
    for root in (owner, owner.parent / "kd4"):
        for config in ("scripts/build/build-resources.toml",
                       "codex-rs/rust-settings/build-resources.toml"):
            try:
                return tomllib.loads((root / config).read_text(encoding="utf-8"))
            except FileNotFoundError:
                continue
            except (OSError, ValueError) as error:
                raise ValueError(f"cannot read shared Cargo resource policy {root / config}: {error}") from error
    return {}


def policy(env):
    shared = shared_defaults()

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


def arrival_order_enabled(env):
    """`CODEX_CARGO_BUILD_FIFO=off` restores unordered admission (no ticket, no yielding)."""
    return env.get(PREFIX + "FIFO", "on").strip().casefold() not in ("off", "0", "false", "no")


def host_logical_processor_count(kernel32=None):
    """Read Windows capacity rather than Python's configured worker count."""
    api = kernel32 or ctypes.WinDLL("kernel32", use_last_error=True)
    query = api.GetActiveProcessorCount
    query.argtypes, query.restype = [w.WORD], w.DWORD
    return query(0xffff) or None  # ALL_PROCESSOR_GROUPS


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
    if not row.get("quarantined"):
        return False
    # A vanished Job handle does not establish cleanup. An independently
    # observed reboot can settle older rows; unknown/same-boot stay reserved.
    before, now = row.get("bootId"), _boot_id()
    return not (isinstance(before, str) and re.fullmatch(r"(?!0{32})[0-9a-f]{32}", before)
                and now is not None and before != now)


class ResourceStateError(ValueError):
    """Shared pool state is uncertain; do not admit or loosen existing caps."""


class ResourceCoordinationTimeout(TimeoutError):
    """Another process kept coordination.lock past the allowed acquisition grace."""


class _PerformanceInfo(ctypes.Structure):
    _fields_ = [("cb", w.DWORD)] + [(name, ctypes.c_size_t) for name in (
        "commit", "limit", "peak", "physical", "available", "cache",
        "kernel", "paged", "nonpaged", "page",
    )] + [(name, w.DWORD) for name in ("handles", "processes", "threads")]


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
        handle = None
        heartbeat_at = 0.0
        while handle is None:
            if cancellable:
                check_operation()
            now = time.monotonic()
            if on_wait is not None and now >= heartbeat_at:
                on_wait()
                heartbeat_at = now + WAITER_ACTIVE_SECONDS / 4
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
        return value[1] if value[0] == 5 else 0  # ENABLE | HARD_CAP

    @cached_property
    def _performance_query(self):
        query = ctypes.WinDLL("psapi", use_last_error=True).GetPerformanceInfo
        query.argtypes, query.restype = [ctypes.POINTER(_PerformanceInfo), w.DWORD], w.BOOL
        return query

    def snapshot(self):
        info = _PerformanceInfo()
        info.cb = ctypes.sizeof(info)
        if not self._performance_query(ctypes.byref(info), info.cb):
            raise ctypes.WinError(ctypes.get_last_error())
        return {
            "commitBytes": info.commit * info.page, "commitLimitBytes": info.limit * info.page,
            "physicalBytes": info.physical * info.page, "availablePhysicalBytes": info.available * info.page,
        }

    def system_times(self):
        times = [w.FILETIME() for _ in range(3)]
        if not self.api.GetSystemTimes(*(ctypes.byref(value) for value in times)):
            raise ctypes.WinError(ctypes.get_last_error())
        idle, kernel, user = [(value.dwHighDateTime << 32) | value.dwLowDateTime for value in times]
        return idle, kernel + user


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
    """Whole-host CPU accounting, including Windows processor groups."""
    def __init__(self, api):
        self.api = api
        self.host_processor_count = api.api.GetActiveProcessorCount(0xffff) or None  # ALL_PROCESSOR_GROUPS
        self.group_count = api.api.GetActiveProcessorGroupCount()
        self.previous = self.pdh = self.error = None
        self.source = None
        if self.group_count == 1:
            self.source = "GetSystemTimes"
        elif self.group_count > 1:
            self.source = "PDH Processor Information group totals"
            self.group_sizes = [api.api.GetActiveProcessorCount(group) for group in range(self.group_count)]
            if not all(self.group_sizes) or sum(self.group_sizes) != self.host_processor_count:
                self.error = "inconsistent active processor group sizes"
            else:
                try:
                    self.pdh = PdhCounters(
                        (group, rf"\Processor Information({group},_Total)\% Processor Time")
                        for group in range(self.group_count))
                except OSError as error:
                    self.error = str(error)
        else:
            self.error = "no active processor groups reported"

    def sample(self):
        result = {"systemCpuPercent": None, "systemCpuScope": "host",
                  "systemCpuSource": self.source, "systemCpuProcessorGroups": self.group_count}
        if self.error:
            result["systemCpuError"] = self.error
        elif self.pdh is not None:
            values = self.pdh.sample()
            if "error" in values:
                result["systemCpuError"] = values["error"]
            else:
                result["systemCpuGroupSamples"] = [
                    {"group": group, "activeLogicalProcessors": size, "percent": values[group]}
                    for group, size in enumerate(self.group_sizes)
                ]
                result["systemCpuPercent"] = sum(
                    values[group] * size for group, size in enumerate(self.group_sizes)
                ) / self.host_processor_count
        else:
            # GetSystemTimes only accounts for the caller's primary group when
            # Windows has more than one; never use it as a multi-group fallback.
            try:
                idle, total = self.api.system_times()
            except OSError as error:
                self.previous = None
                result["systemCpuError"] = str(error)
                return result
            result.update(systemCpuIdle100ns=idle, systemCpuTotal100ns=total)
            if self.previous is not None:
                total_delta = total - self.previous[1]
                idle_delta = idle - self.previous[0]
                if total_delta > 0 and 0 <= idle_delta <= total_delta:
                    result["systemCpuPercent"] = 100 * (total_delta - idle_delta) / total_delta
            self.previous = idle, total
        return result

    def close(self):
        if self.pdh is not None:
            self.pdh.close()


def _safe_directory(root):
    for path in (root, *root.parents):
        if path.exists() and path.lstat().st_file_attributes & 0x400:
            raise ValueError(f"resource state cannot use a reparse point: {path}")
    root.mkdir(parents=True, exist_ok=True)


def _active(api, root, *, cache=None):
    rows = []
    live_cache = {}
    reclaimed = False
    for path in sorted(root.glob("*.json")):
        try:
            entry = stamp = None
            if cache is not None:
                # Lease JSON is published by atomic replacement. Stat the live
                # path so a replacement (including quarantine) invalidates it.
                info = path.stat()
                if info.st_ino:
                    stamp = (info.st_dev, info.st_ino, info.st_ctime_ns, info.st_mtime_ns, info.st_size)
                    entry = cache.get(path)
            row = entry[1] if entry is not None and entry[0] == stamp else json.loads(path.read_text(encoding="utf-8"))
            if (not isinstance(row, dict)
                    or len(path.stem) != 32 or any(c not in "0123456789abcdef" for c in path.stem)
                    or row.get("schemaVersion") != 1
                    or not isinstance(row.get("policy"), dict)
                    or any(type(row["policy"].get(key)) is not int or row["policy"][key] < 1 for key in _POLICY_FIELDS)
                    or row["policy"]["cpuPercent"] > 100
                    or type(row.get("reservedBytes")) is not int or row["reservedBytes"] < 1
                    or type(row.get("jobs")) is not int or row["jobs"] < 1
                    or type(row.get("cold")) is not bool
                    or row.get("jobName") != "Global\\CodexCargoResource-" + path.stem):
                raise ValueError("invalid lease identity or accounting fields")
        except (OSError, ValueError) as error:
            # Unknown reservations block new admission. Running jobs retain
            # their installed cap; malformed state is never reclaimed here.
            raise ResourceStateError(f"cannot authenticate build resource lease {path}: {error}") from error
        lease_path = path.with_suffix(".lock")
        handle = api.exclusive(lease_path)
        if handle is None:
            rows.append(row)
            if stamp is not None:
                live_cache[path] = stamp, row
            continue
        try:
            # A publisher may quarantine without coordination while it
            # owns the lock. Reread after exclusive acquisition before disposal.
            try:
                observed = json.loads(path.read_text(encoding="utf-8"))
            except (OSError, ValueError) as error:
                raise ResourceStateError(f"cannot reread build resource lease {path}: {error}") from error
            if observed != row:
                raise ResourceStateError(f"resource lease changed during custody acquisition: {path}")
            if _lease_has_live_custody(api, row):
                rows.append(row)
                if stamp is not None:
                    live_cache[path] = stamp, row
                continue
            path.unlink()
            reclaimed = True
            # Close before unlinking on Windows, still under coordination.
        finally:
            api.api.CloseHandle(handle)
        lease_path.unlink(missing_ok=True)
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


def _rate_for_pool(rows):
    return cpu_ceiling(min(row["policy"]["cpuPercent"] for row in rows), len(rows))


def _rebalance(api, rows):
    if not rows:
        return
    rate = _rate_for_pool(rows)
    for row in rows:
        with api.job(row["jobName"]) as handle:
            if handle:
                current = None
                with contextlib.suppress(OSError):
                    current = api.cpu_rate(handle)
                if current != rate:
                    api.set_cpu(handle, rate)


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


# A refused request keeps an arrival ticket, waiters/<sequence>-<token>.json,
# refreshed (mtime) on each of its passes. Tickets are read and written only
# under coordination.lock. A ticket not refreshed within WAITER_ACTIVE_SECONDS
# (dead, abandoned, cancelled or lane-blocked owner) holds nobody back.
WAITER_ACTIVE_SECONDS = 1.0
WAITER_PRUNE_SECONDS = 60.0
_WAITER_NAME = re.compile(r"\d{20}-[0-9a-f]{32}\.json")
_POLICY_FIELDS = ("maxActive", "maxCold", "cpuPercent", "memoryPerJobBytes", "coldBaseBytes",
                  "warmBaseBytes", "physicalReserveBytes", "commitReserveBytes")


def _arrival_ticket(folder, token):
    """Allocate an increasing queue position under coordination.lock."""
    _safe_directory(folder)
    sequence_path = folder / "sequence"
    try:
        previous = json.loads(sequence_path.read_text(encoding="utf-8"))
    except FileNotFoundError:
        # Older participants use wall-clock filenames with the same layout.
        # Preserve their positions when the sequence is first installed.
        with os.scandir(folder) as entries:
            previous = max((int(entry.name[:20]) for entry in entries
                            if _WAITER_NAME.fullmatch(entry.name)), default=0)
    if type(previous) is not int or not 0 <= previous < 10**20 - 1:
        raise ValueError(f"invalid Cargo waiter sequence: {sequence_path}")
    order = max(time.time_ns(), previous + 1)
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


def _waiters(root, own_name, *, prune_newer=False):
    """Live waiters that arrived before own_name, oldest first.

    A refused request yields only to older waiters that the unchanged formula
    would admit (simulated in arrival order); an older waiter refused by a cap or
    headroom never holds back a later request that fits. Long-stale tickets are
    removed here, under coordination.
    """
    folder = root / "waiters"
    try:
        with os.scandir(folder) as entries:
            names = sorted(entry.name for entry in entries
                           if _WAITER_NAME.fullmatch(entry.name)
                           and (entry.name < own_name or prune_newer and entry.name != own_name))
    except FileNotFoundError:
        return []
    now = time.time()
    older = []
    for name in names:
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


# Only use the default mappings after refusing overrides at launch.
_CARGO_SHORTHANDS = {"b": "build", "c": "check", "d": "doc", "r": "run", "t": "test", "rm": "remove"}
_CARGO_BUILDS = {
    "build", "check", "rustc", "rustdoc", "fix", "clippy", "doc",
    "run", "test", "bench", "package", "install", "publish", "llvm-cov",
}
_CARGO_NON_BUILDS = {
    "add", "clean", "fetch", "fmt", "generate-lockfile", "help", "info", "init",
    "locate-project", "login", "logout", "metadata", "new", "owner", "read-manifest",
    "remove", "report", "search", "tree", "uninstall", "update", "vendor",
    "verify-project", "version", "yank",
}
_CARGO_EXTERNAL = {"clippy", "fmt", "llvm-cov", "nextest"}
_NEXTEST_BUILDS = {"archive", "bench", "b", "list", "run", "r"}
_NEXTEST_NON_BUILDS = {"help", "self", "show-config"}
_CARGO_BUILD_OPTIONS_WITH_VALUES = {
    "--config", "--target-dir", "--manifest-path", "--target", "--profile", "--cargo-profile",
    "-p", "--package", "-F", "--features", "--bin", "--example", "--test", "--bench",
    "--exclude", "--color", "-Z", "--message-format", "--crate-type", "--print",
    "--artifact-dir", "--out-dir",
}
_NEXTEST_BUILD_OPTIONS_WITH_VALUES = {
    "--test-threads", "-j", "--filter-expr", "-E", "--archive-file", "--binaries-metadata",
}


def _require_budgetable(command):
    raise ValueError(f"managed Cargo resources cannot bound {command}; select a direct Cargo invocation")


def _refuse_cargo_alias(name, source):
    if name in _CARGO_SHORTHANDS:
        raise ValueError(f"Cargo alias {name!r} in {source} overrides a managed shorthand; "
                         f"use 'cargo {_CARGO_SHORTHANDS[name]}' explicitly or remove the alias")
    raise ValueError(f"Cargo alias {name!r} in {source} shadows a managed plugin; remove the alias")


def _check_external_cargo_alias(command, env, cwd):
    """Refuse configured shorthand and plugin aliases in the original dispatch context."""
    from scripts.build.managed_cargo.cargo_command import (
        _cargo_global_values, _cargo_invocation_index, _cargo_subcommand_index, _cargo_working_directory,
    )

    start = _cargo_invocation_index(command)
    if start is None:
        return
    cargo = command[start:]
    index = _cargo_subcommand_index(cargo)
    if index is None:
        return
    name = cargo[index]
    if name not in _CARGO_EXTERNAL and name not in _CARGO_SHORTHANDS:
        return

    env = {key.upper(): value for key, value in env.items()}
    env_key = "CARGO_ALIAS_" + name.upper().replace("-", "_")
    if env_key in env or "CARGO_ALIAS_" + name.upper() in env:
        _refuse_cargo_alias(name, env_key)

    def includes(document, source):
        aliases, included = document.get("alias", {}), document.get("include", [])
        if not isinstance(aliases, dict):
            raise ValueError(f"cannot verify managed Cargo alias {name!r} in {source}")
        if name in aliases:
            _refuse_cargo_alias(name, source)
        if isinstance(included, str):
            included = [included]  # Older Cargo accepted a single include path.
        if not isinstance(included, list):
            raise ValueError(f"cannot verify managed Cargo includes in {source}")
        return included

    directory = _cargo_working_directory(command, Path(cwd) if cwd is not None else None)
    default_home = env.get("USERPROFILE") or Path.home()
    home = env.get("CARGO_HOME") or str(Path(default_home) / ".cargo")
    candidates = [f / ".cargo" for f in (directory, *directory.parents)] + [directory / home]
    files = []
    for folder in candidates:
        legacy = folder / "config"
        # Cargo prefers the extensionless config if both names exist.
        files.append((legacy if legacy.is_file() else folder / "config.toml", True))
    for option, value in _cargo_global_values(cargo, index):
        if option != "--config":
            continue
        if "=" in value:
            if includes(tomllib.loads(value), "--config"):
                _require_budgetable(f"Cargo include override before {name!r}")
        else:
            files.append((directory / value, False))
    checked = set()
    while files:
        path, optional = files.pop()
        path = Path(os.path.abspath(path))
        if path in checked:
            continue
        try:
            document = tomllib.loads(path.read_text(encoding="utf-8-sig"))
        except (FileNotFoundError, NotADirectoryError):
            if not optional:
                raise
            continue
        checked.add(path)
        for include in includes(document, path):
            if isinstance(include, str):
                files.append((path.parent / include, False))
            elif (isinstance(include, dict) and isinstance(include.get("path"), str)
                  and type(include.get("optional", False)) is bool):
                files.append((path.parent / include["path"], include.get("optional", False)))
            else:
                raise ValueError(f"cannot verify managed Cargo alias {name!r}: invalid include in {path}")


def budget_command(command, jobs, env, *, checked_aliases=False):
    """Enforce the admitted cap without normalizing unverified shorthand names."""
    from scripts.build.managed_cargo.cargo_command import (
        NEXTEST_GLOBAL_OPTIONS_WITH_VALUES, _cargo_global_option, _cargo_subcommand_index,
    )
    result = list(command)
    logical = host_logical_processor_count() or 1
    for name in ("CARGO_BUILD_JOBS", PREFIX + "MAX_JOBS"):
        if env.get(name):
            jobs = min(jobs, _jobs_value(env[name], logical))
    start = 0
    if result and Path(result[0]).stem.lower() == "rustup" and result[1:2] == ["run"]:
        start = 4 if result[2:3] == ["--install"] else 3
    if len(result) > start and Path(result[start]).stem.lower() == "cargo":
        index = _cargo_subcommand_index(result[start:])
        index = index + start if index is not None else None
        if index is None:
            if "--" in result[start + 1:-1]:
                _require_budgetable("a Cargo command after a leading -- separator")
            return result, jobs
        name = result[index]
        if name in _CARGO_SHORTHANDS:
            env_key = f"CARGO_ALIAS_{name.upper()}"
            if any(key.upper() == env_key for key in env):
                _refuse_cargo_alias(name, env_key)
        subcommand = _CARGO_SHORTHANDS.get(name, name)
        if checked_aliases:
            result[index] = subcommand
        jobs_option, short_jobs = '--jobs', True
        if subcommand == 'nextest':
            nextest_start = index + 1
            index = _cargo_subcommand_index(
                result, start_index=nextest_start,
                global_options_with_values=NEXTEST_GLOBAL_OPTIONS_WITH_VALUES | {'--config', '-C', '-Z'},
            )
            if index is None:
                if "--" in result[nextest_start:-1]:
                    _require_budgetable("a Cargo nextest command after a leading -- separator")
                return result, jobs
            if result[index] in _NEXTEST_NON_BUILDS:
                return result, jobs
            if result[index] not in _NEXTEST_BUILDS:
                _require_budgetable(f"cargo nextest {result[index]!r}")
            separator = result.index("--", index + 1) if "--" in result[index + 1:] else len(result)
            if result[index] != "archive" and any(
                token.partition("=")[0] in {"--archive-file", "--binaries-metadata"}
                for token in result[index + 1:separator]
            ):
                return result, jobs
            jobs_option, short_jobs = '--build-jobs', False
        elif subcommand in _CARGO_NON_BUILDS:
            return result, jobs
        elif subcommand not in _CARGO_BUILDS:
            _require_budgetable(f"cargo {subcommand!r}")
        elif subcommand == "llvm-cov" and index + 1 < len(result):
            mode = result[index + 1]
            if mode in {"report", "clean", "show-env"}:
                return result, jobs
            if mode in {"run", "test", "nextest", "nextest-archive"}:
                index += 1
            if mode in {"nextest", "nextest-archive"}:
                jobs_option, short_jobs = "--build-jobs", False
        rebuilt = result[:index + 1]
        with_values = _CARGO_BUILD_OPTIONS_WITH_VALUES
        if not short_jobs:
            with_values = with_values | _NEXTEST_BUILD_OPTIONS_WITH_VALUES
        i = index + 1
        while i < len(result):
            token = result[i]
            if token == "--":
                rebuilt.extend(result[i:])
                break
            data = _cargo_global_option(result, i, with_values, short_flags="qvrhVln")
            if data is not None:
                width = data[2]
                rebuilt.extend(result[i:i + width])
                i += width
                continue
            cluster = re.fullmatch(r"-([qvrhVln]*)j(.*)", token) if short_jobs else None
            if token == jobs_option or (cluster and not cluster[2]):
                if i + 1 == len(result) or result[i + 1] == "--":
                    raise ValueError(f"{token} requires a Cargo job count")
                i += 1
                jobs = min(jobs, _jobs_value(result[i].removeprefix("="), logical))
            elif token.startswith(jobs_option + '='):
                jobs = min(jobs, _jobs_value(token.split('=', 1)[1], logical))
            elif cluster:
                jobs = min(jobs, _jobs_value(cluster[2].removeprefix("="), logical))
            else:
                rebuilt.append(token)
            if cluster and cluster[1]:
                rebuilt.append("-" + cluster[1])
            i += 1
        # --config (including config files) overrides CARGO_BUILD_JOBS.
        # Enforce the selected cap only in the executed vector; callers
        # retain the original command as the build/reuse identity.
        result = rebuilt[:index + 1] + [jobs_option, str(jobs)] + rebuilt[index + 1:]
    return result, jobs


class BuildResourcesBusy(RuntimeError):
    pass


class BuildLease:
    PROGRESS_SECONDS = 60.0
    RETAINED_SAMPLES = 600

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
        self.last_poll = float("-inf")
        self.started_at = None
        self.rows = deque(maxlen=self.RETAINED_SAMPLES)
        self.first_sample = self.cpu_cap_violation = None
        self.sample_count = 0
        self.peak_system_commit = self.minimum_physical = None
        self.active_cache = {}
        self.wait_started = None
        self.wait_reasons = set()
        self.progress_reported_at = None
        self.coordination_reported_at = float("-inf")
        self.finished = False
        self.receipt_path = self.root / "receipts" / (self.token + ".json")
        self.record["receiptPath"] = str(self.receipt_path)
        self.ordered = arrival_order_enabled(env)
        self.waiter_path = None  # Named at the first coordinated pass; a pruned ticket keeps its place.
        self.waiter_cold = None  # The registered ticket's cold value; None while no ticket exists.
        self.waiter_cleanup_at = float("-inf")
        # The first admission pass measures host CPU use over a short interval.
        # Start it here, before the caller's other preparation.
        self.cpu_read_at = time.perf_counter()
        self.cpu_reading = self._system_times()

    def _system_times(self):
        with contextlib.suppress(OSError):
            return self.api.system_times()
        return None

    def _idle_processors(self):
        """Idle logical processors since this lease's previous reading."""
        reading = self._system_times()
        idle = idle_processors(self.cpu_reading, reading, host_logical_processor_count() or 1)
        if reading is not None and (self.cpu_reading is None or reading[1] > self.cpu_reading[1]):
            self.cpu_reading = reading
        return idle

    def acquire(self, *, wait=True):
        if self.wait_started is None:
            self.wait_started = time.perf_counter()
            # Wait only for what is left of the interval started in __init__.
            time.sleep(max(0.0, 0.1 - (self.wait_started - self.cpu_read_at)))
        started = self.wait_started
        reasons = self.wait_reasons
        while True:
            check_operation()
            coordination = contextlib.ExitStack()
            try:
                coordination.enter_context(self.api.coordination(self.root, on_wait=self._heartbeat_waiter))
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
                rows, reclaimed = _active(self.api, self.root)
                memory = self.api.snapshot()
                idle = self._idle_processors()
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
                if self.ordered and self.waiter_path is None:
                    try:
                        self.waiter_path = _arrival_ticket(self.root / "waiters", self.token)
                    except (OSError, ValueError) as error:
                        # As with a failed heartbeat, no durable ticket means
                        # this request is unordered for this pass.
                        self.record["waiterError"] = f"{type(error).__name__}: {error}"
                now = time.perf_counter()
                prune_newer = now - self.waiter_cleanup_at >= WAITER_PRUNE_SECONDS
                log_progress = wait and now - (self.progress_reported_at or started) >= self.PROGRESS_SECONDS
                if self.waiter_path is not None and (reason is None or prune_newer or log_progress):
                    if prune_newer:
                        self.waiter_cleanup_at = now
                    reserved = 0
                    for waiter in _waiters(self.root, self.waiter_path.name, prune_newer=prune_newer):
                        verdict, granted, start, _ = _admission(
                            waiter["policy"], waiter["cold"], rows + ahead, memory, future + reserved, settled, idle)
                        if verdict is None:
                            ahead.append(waiter)
                            # Match what admission will reserve after respecting
                            # the older request's explicit Cargo jobs cap.
                            jobs_to_reserve = min(granted, waiter.get("jobLimit", granted))
                            reserved += start + jobs_to_reserve * waiter["policy"]["memoryPerJobBytes"]
                    if ahead and reason is None:
                        queued, granted, _, _ = _admission(
                            self.policy, self.cold, rows + ahead, memory, future + reserved, settled, idle)
                        if queued is None:
                            jobs = granted  # Leave the admissible older waiters their reservations.
                        else:
                            reason = "earlier_waiter"
                if reason is None:
                    self.command, jobs = budget_command(self.record["command"], jobs, self.env)
                    self.row = {"schemaVersion": 1, "jobName": self.job_name, "pid": os.getpid(),
                                "cold": self.cold, "jobs": jobs, "policy": self.policy,
                                "reservedBytes": base + jobs * self.policy["memoryPerJobBytes"],
                                "admittedAt": wall}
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
                if self.waiter_path is not None:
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
            _, job_limit = budget_command(self.record["command"], host_logical_processor_count() or 1, self.env)
            self.waiter_path.write_text(json.dumps({"schemaVersion": 1, "pid": os.getpid(), "cold": cold,
                                                    "policy": self.policy, "jobLimit": job_limit}), encoding="utf-8")
            self.waiter_cold = cold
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
        # The primary is still suspended; enforce its cap before resume.
        with self.api.coordination(self.root):
            rows, _ = _active(self.api, self.root, cache=self.active_cache)
            if not any(row["jobName"] == self.job_name for row in rows):
                raise RuntimeError("admitted Cargo resource lease disappeared before job resume")
            _rebalance(self.api, rows)
            rate = _rate_for_pool(rows)
            self.api.set_cpu(job.handle, rate)
        self.record["hostLogicalProcessorCount"] = host_logical_processor_count(self.api.api)
        try:
            self.paging = PagingCounters()
            self.system_cpu = SystemCpuCounters(self.api)
        except (OSError, ValueError) as error:
            self.record["measurementError"] = f"{type(error).__name__}: {error}"
        self.measure(rows, rate)

    def poll(self, force=False):
        now = time.perf_counter()
        if not self.job or (not force and now - self.last_poll < 0.5):
            return
        self.last_poll = now
        try:
            with self.api.coordination(self.root, timeout=0):
                rows, reclaimed = _active(self.api, self.root, cache=self.active_cache)
                rate = None
                with contextlib.suppress(OSError):
                    rate = self.api.cpu_rate(self.job.handle)
                # Admission, readiness, and release update the pool under this
                # lock. Stable measurement only reads the current job's rate.
                if rows and (reclaimed or rate != _rate_for_pool(rows)):
                    _rebalance(self.api, rows)
                    rate = self.api.cpu_rate(self.job.handle)
        except ResourceCoordinationTimeout:
            # A stalled holder must not kill the running build: skip this sample.
            self.record["coordinationSkips"] = self.record.get("coordinationSkips", 0) + 1
            return
        except ResourceStateError as error:
            self.record["poolObservationError"] = str(error)
            rows, rate = None, None
        self.measure(rows, rate)

    def measure(self, rows, rate):
        try:
            job = self.job.build_resource_receipt()
            measured_at = time.perf_counter()
            system = self.api.snapshot()
            cpu = self.system_cpu.sample() if self.system_cpu else {"systemCpuPercent": None}
            percent = cpu.pop("systemCpuPercent")
            sample = {"elapsedSeconds": measured_at - self.started_at,
                      "activeBuilds": len(rows) if rows is not None else None,
                      "cpuRate": rate, "job": job, "system": {**system, **cpu},
                      "paging": self.paging.sample() if self.paging else {"error": "not initialized"}}
        except (OSError, ValueError, TimeoutError) as error:
            self.record["measurementError"] = f"{type(error).__name__}: {error}"
            return
        if self.rows:
            previous = self.rows[-1]
            elapsed = sample["elapsedSeconds"] - previous["elapsedSeconds"]
            host_count = self.record.get("hostLogicalProcessorCount")
            sample["buildCpuPercentOfHost"] = 100 * (
                sample["job"]["totalCpuSeconds"] - previous["job"]["totalCpuSeconds"]
            ) / (elapsed * host_count) if elapsed and host_count else None
            sample["systemCpuPercent"] = percent
        else:
            self.first_sample = sample
        # Preserve a diagnostic witness even if its place in the trace ages out.
        if rows and rate is not None and self.cpu_cap_violation is None and rate > _rate_for_pool(rows):
            self.cpu_cap_violation = self.sample_count, sample
        self.rows.append(sample)
        self.sample_count += 1
        commit, physical = system["commitBytes"], system["availablePhysicalBytes"]
        self.peak_system_commit = commit if self.peak_system_commit is None else max(self.peak_system_commit, commit)
        self.minimum_physical = physical if self.minimum_physical is None else min(self.minimum_physical, physical)

    def stopped(self, job):
        try:
            try:
                terminal = job.build_resource_receipt()
                elapsed = time.perf_counter() - self.started_at if self.started_at is not None else 0
                host_count = self.record.get("hostLogicalProcessorCount")
                self.record.update(terminal=terminal, compileTreeMs=elapsed * 1000,
                    averageCpuPercentOfHost=100 * terminal["totalCpuSeconds"] / (elapsed * host_count)
                    if elapsed and host_count else None)
            except Exception as error:
                self.record["measurementError"] = f"{type(error).__name__}: {error}"
            try:
                self.poll(force=True)
            except Exception as error:
                # Optional telemetry must not mask terminal accounting.
                self.record.setdefault("measurementError", f"{type(error).__name__}: {error}")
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
                    try:
                        rows, _ = _active(self.api, self.root)
                    except ResourceStateError as error:
                        self.record["poolObservationError"] = str(error)
                    else:
                        _rebalance(self.api, rows)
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
        self.finished = True
        try:
            try:
                self._withdraw()
            finally:
                self.release(quarantined=quarantined)
        finally:
            record = self.record
            first_recent = self.sample_count - len(self.rows)
            samples = [self.first_sample] if first_recent else []
            if self.cpu_cap_violation is not None:
                index, witness = self.cpu_cap_violation
                if 0 < index < first_recent:
                    samples.append(witness)
            samples.extend(self.rows)
            record.update(samples=samples, sampleCount=self.sample_count, samplesOmitted=self.sample_count - len(samples))
            record["measurementScope"] = {
                "jobPeaks": "kernel lifetime committed-memory peaks; not resident working set or pagefile I/O",
                "systemMemory": "0.5s samples; aggregates use all observations, not lifetime peaks",
                "samples": "recent samples plus first observation and first shared CPU cap violation, if any",
                "systemCpu": "host-wide busy percent; processor groups weighted by active logical processors",
                "jobCpu": "job CPU time divided by wall time and the native active host processor count",
                "paging": "PDH system-wide physical page input/output rates; not attributable to this build",
                "pageFaults": "job faults include soft faults; not a hard-paging count",
                "resourceWait": "elapsed resource admission interval, including retried lane probes",
            }
            if self.rows:
                record["sampledPeakSystemCommitBytes"] = self.peak_system_commit
                record["sampledMinimumAvailablePhysicalBytes"] = self.minimum_physical
            try:
                record["receiptStatus"] = "published"
                write_json_atomic(self.receipt_path, record, exclusive=True)
            except OSError as error:
                record.update(receiptStatus="failed", receiptError=f"{type(error).__name__}: {error}")
                with contextlib.suppress(OSError):
                    print(f"warning: Cargo resource receipt could not be saved: {self.receipt_path}: {error}",
                          file=sys.stderr)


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


def _sample_build_phases(lease, record):
    """Sample only this job. Equal adjacent samples are estimates, not process spans."""
    phases = record["compileAndLink"] = {
        "status": "unobserved", "compilerOnlyMs": None, "linkerPresentMs": None,
        "otherOrUnknownMs": None, "samples": 0, "failedSamples": 0,
        "scope": "250ms job image census; estimates from adjacent matching observations; "
                 "rustc may wait for the linker; short phases, in-process linkers, and tails can be missed",
    }
    last_ms, last_kind = None, None
    linkers = {"link", "lld", "lld-link", "rust-lld", "ld", "ld.lld", "mold"}

    def poll():
        nonlocal last_ms, last_kind
        now = time.perf_counter() * 1000
        if lease.job is None or last_ms is not None and now - last_ms < 250:
            return
        try:
            rows = lease.job.member_memory_receipts(include_census=True)["members"]
            images = {os.path.splitext(os.path.basename(row["image_path"]))[0].casefold()
                      for row in rows if row.get("image_path")}
            kind = ("linkerPresentMs" if images & linkers else
                    "compilerOnlyMs" if "rustc" in images and not any(not r.get("image_path") for r in rows)
                    else "otherOrUnknownMs")
            phases["samples"] += 1
        except (OSError, ValueError, TimeoutError) as error:
            phases["failedSamples"] += 1
            phases["lastError"] = str(error)
            kind = None
        if last_ms is not None:
            bucket = kind if kind is not None and last_kind == kind and now - last_ms <= 500 else "otherOrUnknownMs"
            phases[bucket] = (phases[bucket] or 0) + now - last_ms
        if kind is not None:
            phases["status"] = "sampled"
            if kind != "otherOrUnknownMs":
                phases[kind] = phases[kind] or 0
        last_ms, last_kind = now, kind

    return poll


def run_build(command, *, cold=True, resource_record=None, lane_wait_ms=0.0, lease=None, wait=True,
              observe_units=False, **kwargs):
    """One owned compilation; nested managed wrappers share their owning lease."""
    if os.name != "nt":
        raise ValueError("adaptive build resources require Windows")
    from scripts.build.rust_build_status import _cargo_subcommand_index

    inherited_env = kwargs.pop("env", None)
    env = dict(os.environ if inherited_env is None else inherited_env)
    record = resource_record if resource_record is not None else {}
    record.update(schemaVersion=1, command=list(command), laneWaitMs=lane_wait_ms,
                  status="pending", samples=[], startedUtc=time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()))
    inherited = _inherited_lease(env) if lease is None else None
    if inherited is not None:
        _check_external_cargo_alias(command, env, kwargs.get("cwd"))
        adjusted, jobs = budget_command(command, inherited["jobs"], env, checked_aliases=True)
        record.update(status="inherited", jobs=jobs, executedJobs=jobs,
                      parentJob=inherited["jobName"], executedCommand=adjusted)
        kwargs["creationflags"] = compiler_creation_flags(
            adjusted, _cargo_subcommand_index, kwargs.get("creationflags", 0),
        )
        return run_owned(adjusted, env={**env, "CARGO_BUILD_JOBS": str(jobs)}, **kwargs)
    lease = lease if lease is not None else BuildLease(env, cold, record)
    quarantine = False
    primary = None
    try:
        if lease.handle is None and not lease.acquire(wait=wait):
            raise BuildResourcesBusy("global Cargo resources are busy; command was not executed")
        # Admission may precede target-dir/message-format insertion by the lane
        # owner. Reapply the selected job cap to the final, owned command.
        _check_external_cargo_alias(command, env, kwargs.get("cwd"))
        lease.command, launch_jobs = budget_command(command, record["jobs"], env, checked_aliases=True)
        env.update({PREFIX + "LEASE": lease.token, PREFIX + "RESOURCE_ROOT": str(lease.root),
                    "CARGO_BUILD_JOBS": str(launch_jobs)})
        record.update(executedCommand=lease.command, executedJobs=launch_jobs)
        sample_phases = _sample_build_phases(lease, record) if observe_units else None

        def poll():
            lease.poll()
            if sample_phases is not None:
                sample_phases()

        print(f"Cargo resource budget: jobs={record['jobs']}, cold={lease.cold}; {lease.receipt_path}", file=sys.stderr)
        kwargs["creationflags"] = compiler_creation_flags(
            lease.command, _cargo_subcommand_index, kwargs.get("creationflags", 0),
        )
        result = run_owned(lease.command, env=env, job_name=lease.job_name,
                           on_job_ready=lease.ready, on_job_stopped=lease.stopped,
                           on_poll=poll if sample_phases is not None else lease.poll, **kwargs)
        record.update(status="complete" if result.returncode == 0 else "failed", exitCode=result.returncode)
        return result
    except BaseException as error:
        primary = error
        quarantine = isinstance(error, CleanupFailed)
        record.update(status="busy" if isinstance(error, BuildResourcesBusy) else "failed",
                      error=f"{type(error).__name__}: {error}")
        raise
    finally:
        try:
            lease.finish(quarantined=quarantine)
        except Exception as finalization:
            if primary is None:
                raise
            primary.add_note(f"Cargo resource finalization failed: {finalization!r}")
