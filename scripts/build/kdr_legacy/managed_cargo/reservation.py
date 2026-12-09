"""Coordinate lane admission, warm affinity, queue tickets, and cleanup custody."""

from __future__ import annotations

from contextlib import contextmanager
from contextlib import ExitStack
from dataclasses import dataclass
import json
import math
import os
from pathlib import Path
import re
import stat
import sys
import time
import uuid
from typing import Callable
from typing import BinaryIO
from typing import Iterator
from typing import Mapping
from typing import Sequence

from scripts.common.process_owner import (
    check_operation,
    CleanupFailed,
)
from scripts.common.atomic_json import (
    write_bytes_atomic,
    write_json_atomic,
)

from .build_context import cargo_lane_root_for_build
from .cargo_command import (
    _auto_lane_base,
    _cargo_subcommand_index,
)
from .locking import (
    _process_is_running,
    _release_binary_file_lock,
    _try_acquire_binary_file_lock,
    cargo_lane_coordination_lock,
    cargo_lock_is_busy,
    lane_active_lock_is_held,
    LaneCoordinationTimeout,
)
from .paths import (
    _checked_cargo_lanes_path,
    _is_warm_lane_dir,
    _lane_path_observation,
    _lane_prune_generation,
    _observation_is_indirect,
    _safe_lane_name,
    CARGO_LANES_ROOT_MARKER,
    CARGO_LANES_ROOT_MARKER_CONTENT,
    CargoLanesRootValidationError,
    default_cargo_lanes_root,
    existing_lane_dirs,
    lane_last_used_mtime,
    LANE_LAST_USED_STAMP,
    LANE_RELEASE_TAG,
    REPO_ROOT,
    source_lane_name,
    source_root_identity,
)
from .pruning import release_managed_lane_cache


LANE_COORDINATION_GRACE_SECONDS = 1.0
LANE_COORDINATION_RETRY_FLOOR_SECONDS = 0.05
# A reservation stops retrying once opening the lock file has been refused for
# a non-sharing reason (read-only, ACL) this long; no holder will release that.
LANE_COORDINATION_DENIED_LIMIT_SECONDS = 30.0
# Lanes of one family (`core-tests`, `core-tests-2`, ...) that may build at
# once when cold overflow is allowed. Each lane holds a whole Cargo target, so
# the bound limits memory and disk; explicit prune retention is independent.
DEFAULT_MAX_ACTIVE_LANES_PER_BASE = 8
# In-place builds of one checkout share its source, not a Cargo target, so
# requests for a busy lane family queue behind each other. A request queued
# this long starts a sibling lane, up to this many building at once. A sibling
# compiles cold once and then stays warm for later requests.
IN_PLACE_SIBLING_WAIT_SECONDS = 60.0
IN_PLACE_MAX_ACTIVE_LANES_PER_BASE = 3


DEFAULT_LANE_SEED_REFRESH_SECONDS = 1800
# A waiter refreshes its ticket every reservation pass; one this old is dead.
LANE_QUEUE_TICKET_STALE_SECONDS = 30.0


def lane_seeding_enabled(env: Mapping[str, str] = os.environ) -> bool:
    """`CODEX_CARGO_LANE_SEED=off` keeps every new lane cold (the previous behavior)."""
    return env.get("CODEX_CARGO_LANE_SEED", "auto").strip().casefold() not in ("off", "0", "false", "no")


def lane_seed_refresh_seconds(env: Mapping[str, str] = os.environ) -> float:
    try:
        return max(0.0, float(env.get("CODEX_CARGO_LANE_SEED_REFRESH_SECONDS", "").strip()))
    except ValueError:
        return float(DEFAULT_LANE_SEED_REFRESH_SECONDS)


def lane_fifo_enabled(env: Mapping[str, str] = os.environ) -> bool:
    """`CODEX_CARGO_LANE_FIFO=off` restores unordered capacity polling."""
    return env.get("CODEX_CARGO_LANE_FIFO", "on").strip().casefold() not in ("off", "0", "false", "no")


class _LaneQueueTicket:
    """A lane waiter's arrival-order ticket in its family's queue directory.

    The name prefix fixes arrival order; the suffix is lane eligibility. A
    waiter refused by build-resource admission is marked `.refused` until a
    later pass waits on lanes again, so it never holds back a later waiter that
    fits both the lane and resource pools. Among requests refused by resource
    admission, cargo_resources keeps its own arrival order across families.
    """

    WAITING, REFUSED = ".ticket", ".refused"

    def __init__(self, queue: Path) -> None:
        queue.mkdir(parents=True, exist_ok=True)
        self.queue = queue
        self.stem = f"{time.time_ns():020d}-{os.getpid()}-{uuid.uuid4().hex[:8]}"
        self.path = queue / (self.stem + self.WAITING)
        self.path.touch(exist_ok=False)

    def heartbeat(self) -> None:
        try:
            os.utime(self.path)
        except FileNotFoundError:
            self.path.touch()  # Pruned while stalled; the same name keeps its place.

    def mark(self, *, refused: bool) -> None:
        target = self.queue / (self.stem + (self.REFUSED if refused else self.WAITING))
        if target != self.path:
            try:
                os.replace(self.path, target)
            except FileNotFoundError:
                target.touch()
            self.path = target

    def eligible_ahead(self) -> int:
        """Live waiting tickets ahead of this one; prunes dead or stale tickets."""
        now = time.time()
        ahead = 0
        try:
            entries = sorted(os.scandir(self.queue), key=lambda entry: entry.name)
        except OSError:
            return 0
        for entry in entries:
            stem, suffix = os.path.splitext(entry.name)
            if suffix not in (self.WAITING, self.REFUSED):
                continue
            if stem == self.stem:
                return ahead
            try:
                pid = int(stem.split("-")[1])
                stale = now - entry.stat().st_mtime > LANE_QUEUE_TICKET_STALE_SECONDS
            except (ValueError, IndexError, OSError):
                continue
            if stale or _process_is_running(pid) is False:
                try:
                    os.unlink(entry.path)
                except OSError:
                    pass
                continue
            ahead += suffix == self.WAITING
        return ahead

    def remove(self) -> None:
        for suffix in (self.WAITING, self.REFUSED):
            (self.queue / (self.stem + suffix)).unlink(missing_ok=True)


def max_active_lanes_per_base(
    env: Mapping[str, str] = os.environ, *, default: int = DEFAULT_MAX_ACTIVE_LANES_PER_BASE,
) -> int:
    """`CODEX_CARGO_LANE_MAX_ACTIVE_PER_BASE`, at least one lane."""
    try:
        value = int(env.get("CODEX_CARGO_LANE_MAX_ACTIVE_PER_BASE", "").strip())
    except ValueError:
        return default
    return max(1, value)


def initialize_cargo_lanes_root(repo_root: Path, lane_root: Path) -> Path:
    lane_root = _checked_cargo_lanes_path(lane_root)
    default_root = default_cargo_lanes_root(repo_root)
    lane_root.mkdir(parents=True, exist_ok=True)
    marker = lane_root / CARGO_LANES_ROOT_MARKER

    def valid_marker() -> bool:
        try:
            observation = marker.lstat()
            return (stat.S_ISREG(observation.st_mode)
                    and not _observation_is_indirect(observation)
                    and marker.read_text(encoding="utf-8").strip() == CARGO_LANES_ROOT_MARKER_CONTENT)
        except (OSError, UnicodeError):
            return False

    # A published marker is immutable and was installed atomically. Avoid a
    # separate, unrecorded bounded wait before the reservation's retry loop.
    if valid_marker():
        return lane_root
    with cargo_lane_coordination_lock(lane_root, purpose="lanes root initialization"):
        if _lane_path_observation(marker) is None:
            entries = [entry for entry in lane_root.iterdir()
                       if entry.name != ".lane-coordination.lock"]
            if lane_root != default_root and entries:
                raise CargoLanesRootValidationError(
                    f"custom Cargo lanes root must be empty or contain {CARGO_LANES_ROOT_MARKER}: "
                    f"{lane_root}"
                )
            write_bytes_atomic(marker, f"{CARGO_LANES_ROOT_MARKER_CONTENT}\n".encode(), exclusive=True)
        if not valid_marker():
            raise CargoLanesRootValidationError(
                f"invalid Cargo lanes root marker {marker}"
            )
    return lane_root


@dataclass(frozen=True)
class LaneReservationCandidate:
    name: str
    path: Path
    observation: os.stat_result | None


def _lane_slot_names(base_lane: str) -> tuple[str, ...]:
    return (base_lane, *(f"{base_lane}-{index}" for index in range(2, 66)))


def _scan_lane_reservation_candidates(
    lane_root: Path, base_lane: str, slot_names: Sequence[str],
) -> tuple[list[LaneReservationCandidate], list[LaneReservationCandidate]]:
    """Discover only present lane directories and occupied canonical slots."""
    pattern = re.compile(rf"^{re.escape(base_lane)}(?:-\d+)?$")
    slots = {os.path.normcase(name): name for name in slot_names}
    existing: list[LaneReservationCandidate] = []
    present_slots: set[str] = set()
    with os.scandir(lane_root) as entries:
        for entry in entries:
            name = entry.name
            slot = slots.get(os.path.normcase(name))
            if slot is not None:
                present_slots.add(slot)
            if pattern.fullmatch(name) is None:
                continue
            try:
                observation = entry.stat(follow_symlinks=False)
            except OSError:
                continue
            if stat.S_ISDIR(observation.st_mode) and not _observation_is_indirect(observation):
                existing.append(LaneReservationCandidate(name, Path(entry.path), observation))

    # Placeholder probes also saw canonical junctions and differently
    # spelled Windows aliases. Keep those checks without probing absent slots.
    present_slots.difference_update(candidate.name for candidate in existing)
    return existing, [
        *existing, *(LaneReservationCandidate(name, lane_root / name, None)
                     for name in sorted(present_slots)),
    ]


def _lane_reservation_candidates(
    lane_root: Path,
    base_lane: str,
    *,
    existing: list[LaneReservationCandidate] | None = None,
    slot_names: Sequence[str] | None = None,
) -> list[LaneReservationCandidate]:
    if slot_names is None:
        slot_names = _lane_slot_names(base_lane)
    if existing is None:
        existing, _ = _scan_lane_reservation_candidates(lane_root, base_lane, slot_names)

    def warm_sort_key(
        candidate: LaneReservationCandidate,
    ) -> tuple[float, str, str]:
        assert candidate.observation is not None
        return (
            -lane_last_used_mtime(candidate.path),
            candidate.name.casefold(),
            candidate.name,
        )

    candidates = sorted(existing, key=warm_sort_key)
    observed_names = {candidate.name for candidate in candidates}
    candidates.extend(
        LaneReservationCandidate(name, lane_root / name, None)
        for name in slot_names if name not in observed_names
    )
    return candidates


def _nonnegative_wait_seconds(value: str | float) -> float:
    seconds = float(value)
    if not math.isfinite(seconds) or seconds < 0:
        raise ValueError("wait must be a finite nonnegative number")
    return seconds


def _lane_compile_kind(command: Sequence[str]) -> str | None:
    index = _cargo_subcommand_index(command) if command and Path(command[0]).stem.casefold() == "cargo" else None
    return {"build": "build", "b": "build", "check": "check", "c": "check"}.get(command[index]) if index is not None else None


def _lane_duration_samples(path: Path, command: Sequence[str]) -> dict[str, float]:
    """Advisory durations only; lane and resource locks still own admission."""
    try:
        row = json.loads((path / ".lane-build-duration.json").read_text(encoding="utf-8"))
    except (OSError, ValueError):
        return {}
    if not isinstance(row, dict) or row.get("command") != list(command):
        return {}
    return {
        key: float(row[key]) for key in ("warm", "cold", "seeded")
        if type(row.get(key)) in (int, float) and 0 < row[key] <= 3600
    }


def _observe_lane_duration(
    path: Path, command: Sequence[str], kind: str, seconds: float, *, reuse_samples: bool,
) -> None:
    if not 0 < seconds <= 3600:
        return
    samples = _lane_duration_samples(path, command) if reuse_samples else {}
    samples[kind] = seconds
    try:
        write_json_atomic(path / ".lane-build-duration.json", {"command": list(command), **samples})
    except OSError as error:
        print(f"warning: could not save advisory Cargo lane durations: {error}", file=sys.stderr)


def _prefer_busy_warm_lane(
    busy: Sequence[Path], compatible: set[Path], *, seeded: bool,
    command: Sequence[str] | None, deadline: float, progress: dict[str, object] | None,
) -> bool:
    if command is None or not busy or time.monotonic() >= deadline:
        return False
    histories = {path: _lane_duration_samples(path, command) for path in compatible}
    kind = "seeded" if seeded else "cold"
    prior = [samples[kind] for samples in histories.values() if kind in samples]
    if not prior:
        return False
    now = time.time()
    estimates = []
    for path in busy:
        # Unowned Cargo work has no start timestamp. Even for owned work,
        # reservation age is a proxy, not proof of the active command or ETA.
        warm = histories.get(path, {}).get("warm")
        if warm is None or not lane_active_lock_is_held(path):
            continue
        try:
            age = now - (path / LANE_LAST_USED_STAMP).stat().st_mtime
        except OSError:
            continue
        if age >= 0:
            # Do not spill to a cold compile the instant the holder exceeds a
            # historical warm sample. Charge the overrun as ETA uncertainty so
            # a brief mirror/settlement delay can still leave waiting cheaper,
            # while a long overrun loses to overflow within the existing bound.
            estimates.append(abs(warm - age) + warm)
    if not estimates:
        return False
    via_warm = min(estimates)
    overflow = min(prior)
    wait = via_warm + 1 < overflow
    if progress is not None:
        progress["overflowEstimate"] = {
            "choice": "wait-warm" if wait else "allow-overflow",
            "warmSeconds": round(via_warm, 3), "overflowSeconds": round(overflow, 3),
            "overflowClass": kind, "overflowMeasured": True,
            "basis": "same-command lane history; holder age is a proxy with an overrun penalty",
        }
    return wait

def _lanes_in_use(candidates: Sequence[LaneReservationCandidate]) -> int:
    """Existing lanes of one family that hold a reservation or a Cargo lock."""
    return len(_busy_lane_paths(candidates))


def _busy_lane_paths(candidates: Sequence[LaneReservationCandidate]) -> list[Path]:
    return [
        candidate.path
        for candidate in candidates
        if candidate.path.is_dir()
        and (
            lane_active_lock_is_held(candidate.path)
            or cargo_lock_is_busy(candidate.path, for_admission=True)
        )
    ]


@contextmanager
def _reservation_coordination_lock(
    lane_root: Path, timeout_seconds: float, waits: dict[str, float | str],
) -> Iterator[None]:
    """Coordinate one reservation pass without discarding the wait around it.

    A reservation already waits for busy lanes and refused admission, bounded
    only by the owned operation deadline/cancellation (checked while polling).
    An expired per-attempt grace is reported with its holder and retried, not
    raised, unless the lock file has been access-denied for
    LANE_COORDINATION_DENIED_LIMIT_SECONDS. Root initialization and prune keep
    their bounded failure.
    """
    stack = ExitStack()
    while True:
        try:
            stack.enter_context(cargo_lane_coordination_lock(
                lane_root, timeout_seconds=timeout_seconds, purpose="lane reservation",
            ))
            break
        except LaneCoordinationTimeout as timeout:
            now = time.monotonic()
            waits["count"] = waits.get("count", 0) + 1
            waits["lastHolder"] = timeout.holder
            if timeout.access_denied is None:
                waits.pop("deniedSince", None)
            elif now - waits.setdefault("deniedSince", now) >= LANE_COORDINATION_DENIED_LIMIT_SECONDS:
                raise  # Not contention: nothing releases a read-only or ACL-denied file.
            if now - waits.get("reportedAt", -math.inf) >= 60:
                waits["reportedAt"] = now
                print(
                    f"waiting for lane coordination (the {timeout_seconds:g}s grace expired "
                    f"{int(waits['count'])} time(s) so far; retrying): {timeout}",
                    file=sys.stderr,
                )
            # A zero or tiny grace must not turn the retry into a busy spin.
            time.sleep(LANE_COORDINATION_RETRY_FLOOR_SECONDS)
    waits.pop("deniedSince", None)
    with stack:
        yield


class _ReservationProgress:
    """Wait phases of one lane reservation, kept in a caller-owned dict.

    Phases: coordination-lock (acquiring the shared lock), lane-selection
    (holding it), resource-admission (the caller's admit check, lock released),
    retry-wait (sleep before the next pass), then reserved. `phaseMs` holds
    closed phases; `phase`/`phaseEnteredAt` name the open one.
    """

    REPORT_SECONDS = 60.0

    def __init__(self, base_lane: str, record: dict[str, object] | None) -> None:
        self.base_lane = base_lane
        self.record = {} if record is None else record
        self.started = self.phase_started = self.reported_at = time.monotonic()
        self.phase: str | None = None
        self.record.update(phase=None, phaseMs={}, passes=0, outcomes={}, lastOutcome=None,
                           retryWaitMsByOutcome={}, coordinationGraceExpiries=0,
                           lastCoordinationHolder=None)

    def enter(self, phase: str) -> None:
        now = time.monotonic()
        if self.phase is not None:
            elapsed_ms = (now - self.phase_started) * 1000
            totals = self.record["phaseMs"]
            totals[self.phase] = totals.get(self.phase, 0.0) + elapsed_ms
            if self.phase == "retry-wait":
                retry_totals = self.record["retryWaitMsByOutcome"]
                outcome = self.record["lastOutcome"]
                retry_totals[outcome] = retry_totals.get(outcome, 0.0) + elapsed_ms
        self.phase, self.phase_started = phase, now
        self.record.update(phase=phase, phaseEnteredAt=time.time(),
                           elapsedMs=(now - self.started) * 1000)

    def locked(self, coordination_waits: Mapping[str, object]) -> None:
        self.enter("lane-selection")
        self._copy_coordination(coordination_waits)

    @contextmanager
    def coordinating(self, coordination_waits: Mapping[str, object]) -> Iterator[None]:
        # A deadline or cancellation raised while acquiring the lock skips locked().
        try:
            yield
        finally:
            self._copy_coordination(coordination_waits)

    def _copy_coordination(self, coordination_waits: Mapping[str, object]) -> None:
        self.record["coordinationGraceExpiries"] = int(coordination_waits.get("count", 0))
        if "lastHolder" in coordination_waits:
            self.record["lastCoordinationHolder"] = coordination_waits["lastHolder"]

    def retrying(self, outcome: str) -> None:
        outcomes = self.record["outcomes"]
        outcomes[outcome] = outcomes.get(outcome, 0) + 1
        self.record.update(passes=self.record["passes"] + 1, lastOutcome=outcome,
                           lastPassAt=time.time())
        self.enter("retry-wait")
        now = time.monotonic()
        if now - self.reported_at >= self.REPORT_SECONDS:
            # Phase totals only; the coordination holder has its own report.
            self.reported_at = now
            phases = ", ".join(f"{name} {ms / 1000:.1f}s" for name, ms in self.record["phaseMs"].items())
            print(
                f"still waiting for a Cargo lane for {self.base_lane!r} after "
                f"{now - self.started:.0f}s ({self.record['passes']} passes, last {outcome}; "
                f"by outcome {outcomes}; by phase {phases})",
                file=sys.stderr,
            )


@contextmanager
def _retain_cleanup_failure(phase: str) -> Iterator[None]:
    """Report secondary settlement errors without replacing unconfirmed cleanup."""
    primary = sys.exception()
    try:
        yield
    except Exception as secondary:
        if not isinstance(primary, CleanupFailed):
            raise
        primary.add_note(f"{phase}: {secondary}")


@contextmanager
def _held_lane(active_handle: BinaryIO) -> Iterator[None]:
    try:
        yield
    finally:
        try:
            with _retain_cleanup_failure("Cargo lane unlock"):
                _release_binary_file_lock(active_handle)
        finally:
            with _retain_cleanup_failure("Cargo lane lock close"):
                active_handle.close()


def _owns_release_cache(target: Path, stamp: Path) -> bool:
    """Recognize an unused lane or the last final-consumer generation."""
    observation = _lane_path_observation(stamp)
    if observation is not None:
        if not stat.S_ISREG(observation.st_mode) or _observation_is_indirect(observation):
            return False
        if 0 < observation.st_size <= 128:
            # Live and non-releasing leases write an ordinary timestamp. A tag
            # belongs only to the previous final consumer of this exact lane.
            if re.fullmatch(rb"[^\r\n]+\r?\n" + LANE_RELEASE_TAG + rb"[0-9a-f]{32}\n",
                            stamp.read_bytes()):
                return True
    return all(entry.name in {".lane-active.lock", LANE_LAST_USED_STAMP} for entry in target.iterdir())


@contextmanager
def reserve_cargo_lane(
    *,
    repo_root: Path,
    requested_lane: str,
    command: Sequence[str],
    lane_root: Path | None = None,
    lock_timeout_seconds: float = LANE_COORDINATION_GRACE_SECONDS,
    warm_wait_seconds: float = 0.0,
    allow_cold_overflow: bool = False,
    build_context: Mapping[str, object] | None = None,
    max_active_lanes: int | None = None,
    source_identity: str | None = None,
    rank: Callable[[Path], int] | None = None,
    seeded_overflow: bool = False,
    estimate_overflow: bool = False,
    admit: Callable[[Path], bool] | None = None,
    progress: dict[str, object] | None = None,
    final_consumer: Callable[[Path], bool] | None = None,
    retain_disposable_cache: bool = False,
) -> Iterator[tuple[str, Path]]:
    """Reserve a lane; `rank` orders warm candidates (lower first) before LRU.

    `progress`, when given, is updated in place with the current wait phase and
    per-phase totals, so a caller's receipt keeps them even if the wait fails.
    A final consumer reports that no output remains leased after the body.
    The caller can keep that cache warm until the KDR idle cutoff instead of
    releasing it immediately.
    """
    warm_wait_seconds = _nonnegative_wait_seconds(warm_wait_seconds)
    lock_timeout_seconds = _nonnegative_wait_seconds(lock_timeout_seconds)
    if max_active_lanes is not None and max_active_lanes < 1:
        raise ValueError("max active lanes must be at least 1")
    explicit = requested_lane != "auto"
    # Relative dep-info cannot authenticate a legacy or another checkout's
    # backdated sources. All roots, including the default, need custody.
    base_lane = source_lane_name(
        requested_lane if explicit else _auto_lane_base(command),
        source_identity or source_root_identity(repo_root),
    )
    root = initialize_cargo_lanes_root(repo_root, cargo_lane_root_for_build(
        repo_root, lane_root, base_lane, command, build_context,
    ))
    active_handle: BinaryIO | None = None
    target_dir: Path | None = None
    resolved_lane: str | None = None
    deadline = time.monotonic() + warm_wait_seconds
    adaptive_deadline = deadline + 30
    estimate_command = (
        command if estimate_overflow and build_context is not None and _lane_compile_kind(command) else None
    )
    announced_wait = False
    coordination_waits: dict[str, float | str] = {}
    retry_delay = 0.01
    waits = _ReservationProgress(base_lane, progress)
    # Capacity-bounded families admit waiters in arrival order: a waiter may
    # take a free slot only when fewer live, resource-eligible tickets than
    # free slots precede it. Unrelated families and free lanes beyond the
    # queue are unaffected.
    queue_ticket: _LaneQueueTicket | None = None
    if max_active_lanes is not None and lane_fifo_enabled():
        queue_ticket = _LaneQueueTicket(root.with_name(root.name + "-queue") / base_lane)
    slot_names = _lane_slot_names(base_lane)
    release_generation = None
    with ExitStack() as lane_lock:
        try:
            while active_handle is None:
                active_handle, target_dir, resolved_lane, announced_wait, retry_delay = _reservation_pass(
                    root=root, base_lane=base_lane, explicit=explicit, build_context=build_context,
                    max_active_lanes=max_active_lanes, allow_cold_overflow=allow_cold_overflow,
                    deadline=deadline, rank=rank, admit=admit, waits=waits,
                    estimate_command=estimate_command, seeded_overflow=seeded_overflow,
                    adaptive_deadline=adaptive_deadline, progress=progress,
                    coordination_waits=coordination_waits, lock_timeout_seconds=lock_timeout_seconds,
                    queue_ticket=queue_ticket, announced_wait=announced_wait, retry_delay=retry_delay,
                    lane_lock=lane_lock, slot_names=slot_names,
                )
        finally:
            if waits.phase is not None:
                waits.record["openPhaseMs"] = (time.monotonic() - waits.phase_started) * 1000
            if queue_ticket is not None:
                with _retain_cleanup_failure("Cargo lane queue ticket removal"):
                    queue_ticket.remove()
        waits.record.pop("openPhaseMs", None)
        waits.enter("reserved")
        assert active_handle is not None and target_dir is not None and resolved_lane is not None
        stamp = target_dir / LANE_LAST_USED_STAMP
        owned_cache = False
        if final_consumer is not None:
            try:
                owned_cache = _owns_release_cache(target_dir, stamp)
            except OSError:
                pass  # Uncertain scratch ownership is not deletion authority.
        try:
            stamp.write_text(f"{time.time()}\n", encoding="utf-8")
            yield resolved_lane, target_dir
        finally:
            with _retain_cleanup_failure("Cargo lane last-use stamp"):
                stamp.write_text(f"{time.time()}\n", encoding="utf-8")
        if owned_cache and final_consumer is not None:
            try:
                if final_consumer(target_dir):
                    # Last-use mtime stays the retention input. Keep custody
                    # on the same non-seeded file, never a marker copied
                    # into a different lane's seed template.
                    write_bytes_atomic(stamp, f"{time.time()}\n".encode()
                                       + LANE_RELEASE_TAG + uuid.uuid4().hex.encode() + b"\n")
                    if not retain_disposable_cache:
                        release_generation = _lane_prune_generation(target_dir)
            except OSError as error:
                print(f"warning: Cargo lane release was not recorded for {target_dir}: {error}", file=sys.stderr)
    if release_generation is not None:
        # A racing reservation either holds the lock or advances the stamp.
        release_managed_lane_cache(repo_root, target_dir, release_generation)


def _reservation_pass(
    *, root, base_lane, explicit, build_context, max_active_lanes, allow_cold_overflow, deadline,
    rank, admit, waits, coordination_waits, lock_timeout_seconds, queue_ticket, announced_wait,
    retry_delay, estimate_command, seeded_overflow, adaptive_deadline, progress, lane_lock, slot_names,
):
    """One attempt; register acquired locks in the caller's cleanup scope."""
    active_handle: BinaryIO | None = None
    target_dir: Path | None = None
    resolved_lane: str | None = None
    check_operation()
    busy_reusable = False
    busy_compatible: list[Path] = []
    queued = False
    waits.enter("coordination-lock")
    with waits.coordinating(coordination_waits), _reservation_coordination_lock(
        root, lock_timeout_seconds, coordination_waits,
    ):
        waits.locked(coordination_waits)
        if queue_ticket is not None:
            queue_ticket.heartbeat()
        existing, present = _scan_lane_reservation_candidates(root, base_lane, slot_names)
        # Admission and the FIFO free-slot calculation require only existing lanes.
        in_use = _lanes_in_use(present) if max_active_lanes is not None else 0
        at_capacity = max_active_lanes is not None and in_use >= max_active_lanes
        quarantined = [candidate.path for candidate in present
                       if (candidate.path / ".lane-cleanup-unconfirmed").exists()]
        if quarantined and (
            (max_active_lanes is not None and len(quarantined) >= max_active_lanes)
            or len(quarantined) == len(existing) +
                len(set(slot_names).difference(candidate.name for candidate in existing))
        ):
            raise RuntimeError(
                "Cargo lane admission blocked by unconfirmed cleanup; inspect descendants before "
                "clearing quarantine: " + ", ".join(map(str, sorted(quarantined)))
            )
        if queue_ticket is not None and not at_capacity:
            queued = queue_ticket.eligible_ahead() >= max_active_lanes - in_use
        candidates: Sequence[LaneReservationCandidate] = ()
        if not at_capacity and not queued:
            candidates = _lane_reservation_candidates(
                root, base_lane, existing=existing, slot_names=slot_names,
            )
            warm_paths = {
                candidate.path for candidate in candidates if _is_warm_lane_dir(candidate.path)
            }
            affinities = {path: _lane_cache_affinity(_read_lane_build_context(path), build_context)
                          for path in warm_paths} if build_context is not None else {}
            compatible_paths = (warm_paths if build_context is None
                                else {path for path, affinity in affinities.items() if affinity < 2})
            candidates.sort(
                key=lambda candidate: (
                    candidate.path not in compatible_paths,
                    candidate.path not in warm_paths,
                    rank(candidate.path) if rank is not None and candidate.path in warm_paths else 0,
                    affinities.get(candidate.path, 0),
                    # Cold placeholders keep deterministic base/overflow order.
                    0
                    if not explicit
                    or candidate.path in warm_paths
                    or candidate.name == base_lane
                    else int(candidate.name.removeprefix(base_lane + "-")),
                )
            )
        for candidate in candidates:
            candidate_name = _safe_lane_name(candidate.name)
            candidate_dir = candidate.path
            observation = _lane_path_observation(candidate_dir)
            if observation is not None and _observation_is_indirect(observation):
                raise CargoLanesRootValidationError(
                    f"refusing indirect Cargo lane path {candidate_dir}"
                )
            if (candidate_dir / ".lane-cleanup-unconfirmed").exists():
                continue
            warm = candidate_dir in warm_paths
            compatible = candidate_dir in compatible_paths
            if busy_reusable and not compatible and (compatible_paths or not warm):
                if (not allow_cold_overflow or time.monotonic() < deadline
                        or _prefer_busy_warm_lane(
                            [path for path in busy_compatible if affinities.get(path) == 0],
                            {path for path in compatible_paths if affinities.get(path) == 0},
                            seeded=seeded_overflow and not warm,
                            command=estimate_command, deadline=adaptive_deadline, progress=progress,
                        )):
                    break
            candidate_dir.mkdir(exist_ok=True)
            if cargo_lock_is_busy(candidate_dir, for_admission=True):
                if compatible:
                    busy_compatible.append(candidate_dir)
                busy_reusable |= compatible or not compatible_paths
                continue
            active_handle = _try_acquire_binary_file_lock(
                candidate_dir / ".lane-active.lock"
            )
            if active_handle is not None:
                lane_lock.enter_context(_held_lane(active_handle))
                target_dir = candidate_dir.resolve()
                resolved_lane = candidate_name
                break
            busy_reusable |= compatible or not compatible_paths
            if compatible:
                busy_compatible.append(candidate_dir)
    outcome = "at-capacity" if at_capacity else "queued" if queued else "lanes-busy"
    if active_handle is not None:
        waits.enter("resource-admission")
        if admit is None or admit(target_dir):
            return active_handle, target_dir, resolved_lane, announced_wait, retry_delay
        lane_lock.close()
        outcome = "admission-refused"
    if queue_ticket is not None:
        queue_ticket.mark(refused=outcome == "admission-refused")
    waits.retrying(outcome)
    if not announced_wait:
        print(
            (f"waiting for Cargo build resources for {base_lane!r}"
             if outcome == "admission-refused"
             else f"waiting for a reusable Cargo lane for {base_lane!r}"),
            file=sys.stderr,
        )
        announced_wait = True
    # Release the coordination lock while waiting so owners can finish and
    # other work can reserve unrelated lanes.
    time.sleep(retry_delay)
    retry_delay = min(0.05, retry_delay * 1.5)

    return None, None, None, announced_wait, retry_delay


def _lane_cache_affinity(previous: object, requested: Mapping[str, object]) -> int:
    """Exact context, reusable dependency cache, or unqualified (lower is better).

    Package selection changes the unit graph, not Cargo's authority to decide
    which dependency units are fresh. Never use this for binary admission.
    """
    if previous == requested:
        return 0
    if (not isinstance(previous, dict) or not requested.get("selectedManifest")
            or requested.get("reuseGaps") or previous.get("reuseGaps")):
        return 2
    return 1 if ({k: v for k, v in previous.items() if k != "packages"}
                 == {k: v for k, v in requested.items() if k != "packages"}) else 2


def _read_lane_build_context(target_dir: Path) -> object:
    try:
        return json.loads(
            (target_dir / ".lane-build-context.json").read_text(encoding="utf-8")
        )
    except (OSError, ValueError):
        return None


def _prefer_warm_auto_family(root, preferred, source_identity, context, rank, command):
    suffix = source_lane_name(preferred, source_identity).removeprefix(preferred)
    best = None
    for path in existing_lane_dirs(root):
        matched = re.fullmatch(r"(.+)" + re.escape(suffix) + r"(?:-\d+)?", path.name)
        if (matched is None or not _is_warm_lane_dir(path)
                or (path / ".lane-cleanup-unconfirmed").exists()):
            continue
        affinity = _lane_cache_affinity(_read_lane_build_context(path), context)
        if affinity == 2:
            continue
        family = matched[1]
        try:
            cargo_lane_root_for_build(REPO_ROOT, root, source_lane_name(family, source_identity),
                                      command, context)
        except (ValueError, CargoLanesRootValidationError):
            continue
        # Borrow only a currently available warm slot. Otherwise keep the
        # requested command family and let its reservation/overflow policy run.
        if cargo_lock_is_busy(path, for_admission=True) or lane_active_lock_is_held(path):
            continue
        score = (rank(path) if rank is not None else 0, affinity, family != preferred,
                 -lane_last_used_mtime(path), family)
        if best is None or score < best:
            best = score
    return best
