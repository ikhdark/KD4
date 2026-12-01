"""Own a command through completion and bounded cleanup.

A Windows job contains descendants; POSIX ownership covers only the original
process group. Callers that require containment even when a child changes its
group or session must set require_descendant_containment. On POSIX, keep
SIGCHLD at its default disposition and let the owner reap the primary; use
Popen's wait/poll/communicate rather than reaping it independently.
"""

from __future__ import annotations

# Support direct execution (including python -I) from any working directory.
if __package__ in (None, ""):
    import sys as _sys
    from pathlib import Path as _Path

    _sys.path.insert(0, str(_Path(__file__).resolve().parents[2]))


import argparse
import codecs
import contextlib
import ctypes
import json
import os
import queue
import signal
import subprocess
import sys
import threading
import time
from concurrent.futures import CancelledError, ThreadPoolExecutor
from contextvars import ContextVar, copy_context
from dataclasses import dataclass
from functools import lru_cache
from pathlib import Path

from scripts.build.rust_tool_env import direct_compiler_env

# The PowerShell entrypoint executes this file directly. Resource admission
# imports this owner too: share cancellation context and exception identities.
if __name__ == "__main__":
    sys.modules["scripts.common.process_owner"] = sys.modules[__name__]


class Operation:
    def __init__(self, timeout=None):
        self.deadline = time.monotonic() + timeout if timeout else None
        self.cancelled = threading.Event()
        self.error = None
        self.lock = threading.Lock()

    def check(self):
        if self.cancelled.is_set():
            raise CancelledError("operation cancelled after sibling failure")
        if self.deadline is not None and time.monotonic() >= self.deadline:
            raise TimeoutError("operation deadline expired")


_operation = ContextVar("owned_operation", default=None)


def check_operation():
    current = _operation.get()
    if current is not None:
        current.check()


@contextlib.contextmanager
def operation(timeout=None):
    current = _operation.get()
    if current is not None:
        yield current
        return
    token = _operation.set(Operation(timeout))
    try:
        yield _operation.get()
    finally:
        _operation.reset(token)


class OwnedThreadPoolExecutor(ThreadPoolExecutor):
    def __enter__(self):
        self.scope = operation()
        self.operation = self.scope.__enter__()
        return super().__enter__()

    def submit(self, fn, /, *args, **kwargs):
        context = copy_context()

        def execute():
            token = _operation.set(self.operation)
            try:
                self.operation.check()
                try:
                    return fn(*args, **kwargs)
                except BaseException as error:
                    with self.operation.lock:
                        if self.operation.error is None:
                            self.operation.error = error
                        self.operation.cancelled.set()
                    raise
            finally:
                _operation.reset(token)

        return super().submit(context.run, execute)

    def __exit__(self, kind, value, traceback):
        if kind:
            self.operation.cancelled.set()
        try:
            self.shutdown(wait=True, cancel_futures=bool(kind))
            if isinstance(value, CancelledError) and self.operation.error:
                raise self.operation.error
        finally:
            self.scope.__exit__(kind, value, traceback)


class CleanupFailed(RuntimeError):
    pass


class WindowsJob:
    def __init__(self, name=None):
        from ctypes import wintypes as w

        self.api = ctypes.WinDLL("kernel32", use_last_error=True)
        signatures = {
            "CreateJobObjectW": ([w.LPVOID, w.LPCWSTR], w.HANDLE),
            "SetInformationJobObject": (
                [w.HANDLE, ctypes.c_int, w.LPVOID, w.DWORD],
                w.BOOL,
            ),
            "AssignProcessToJobObject": ([w.HANDLE, w.HANDLE], w.BOOL),
            "TerminateJobObject": ([w.HANDLE, w.UINT], w.BOOL),
            "QueryInformationJobObject": (
                [w.HANDLE, ctypes.c_int, w.LPVOID, w.DWORD, w.LPVOID],
                w.BOOL,
            ),
            "CloseHandle": ([w.HANDLE], w.BOOL),
        }
        for api_name, (args, result) in signatures.items():
            function = getattr(self.api, api_name)
            function.argtypes, function.restype = args, result

        class BasicLimits(ctypes.Structure):
            _fields_ = [
                ("process_time", ctypes.c_int64),
                ("job_time", ctypes.c_int64),
                ("flags", w.DWORD),
                ("min_ws", ctypes.c_size_t),
                ("max_ws", ctypes.c_size_t),
                ("active_limit", w.DWORD),
                ("affinity", ctypes.c_size_t),
                ("priority", w.DWORD),
                ("scheduling", w.DWORD),
            ]

        class ExtendedLimits(ctypes.Structure):
            _fields_ = [
                ("basic", BasicLimits),
                ("io", ctypes.c_uint64 * 6),
                ("process_memory", ctypes.c_size_t),
                ("job_memory", ctypes.c_size_t),
                ("peak_process_memory", ctypes.c_size_t),
                ("peak_job_memory", ctypes.c_size_t),
            ]

        ctypes.set_last_error(0)
        self.handle = self.api.CreateJobObjectW(None, name)
        if not self.handle:
            raise ctypes.WinError(ctypes.get_last_error())
        if ctypes.get_last_error() == 183:
            self.close()
            raise FileExistsError(f"owning job already exists: {name}")
        limits = ExtendedLimits()
        limits.basic.flags = 0x2000  # JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE
        self.limits = limits
        if not self.api.SetInformationJobObject(
            self.handle, 9, ctypes.byref(limits), ctypes.sizeof(limits)
        ):
            self.close()
            raise ctypes.WinError(ctypes.get_last_error())

    def assign_and_resume(self, process, before_resume=None):
        if not self.api.AssignProcessToJobObject(self.handle, int(process._handle)):
            raise ctypes.WinError(ctypes.get_last_error())
        if before_resume is not None:
            before_resume()
        # Popen closes the initial thread handle. Resume the suspended process
        # only after the job owns it, so no descendant can escape assignment.
        resume = ctypes.WinDLL("ntdll").NtResumeProcess
        resume.argtypes, resume.restype = [ctypes.c_void_p], ctypes.c_long
        if resume(int(process._handle)) != 0:
            raise OSError("could not resume owned process")

    def stop(self, deadline):
        if not self.api.TerminateJobObject(self.handle, 1):
            raise ctypes.WinError(ctypes.get_last_error())
        # JOBOBJECT_BASIC_ACCOUNTING_INFORMATION has four LARGE_INTEGERs and
        # four DWORD counters; ActiveProcesses is the third DWORD.
        accounting = ctypes.create_string_buffer(48)
        while True:
            if not self.api.QueryInformationJobObject(
                self.handle, 1, accounting, 48, None
            ):
                raise ctypes.WinError(ctypes.get_last_error())
            if int.from_bytes(accounting.raw[40:44], "little") == 0:
                return
            if time.monotonic() >= deadline:
                raise CleanupFailed("owned job still has active processes")
            time.sleep(0.02)

    def build_resource_receipt(self):
        """Kernel lifetime accounting for this tree, including exited members."""
        accounting = ctypes.create_string_buffer(48)
        limits = type(self.limits)()
        memory = (ctypes.c_uint64 * 2)()
        for kind, value in ((1, accounting), (9, limits), (28, memory)):
            if not self.api.QueryInformationJobObject(
                self.handle, kind, ctypes.byref(value), ctypes.sizeof(value), None
            ):
                raise ctypes.WinError(ctypes.get_last_error())
        user = int.from_bytes(accounting.raw[:8], 'little') / 10_000_000
        kernel = int.from_bytes(accounting.raw[8:16], 'little') / 10_000_000
        return {
            'source': 'QueryInformationJobObject; owning tree including exited members',
            'totalCpuSeconds': user + kernel,
            'peakJobCommitBytes': limits.peak_job_memory,
            'peakProcessCommitBytes': limits.peak_process_memory,
            'currentJobCommitBytes': memory[0],
            'pageFaults': int.from_bytes(accounting.raw[32:36], 'little'),
            'totalProcesses': int.from_bytes(accounting.raw[36:40], 'little'),
            'activeProcesses': int.from_bytes(accounting.raw[40:44], 'little'),
        }

    def close(self):
        if self.handle:
            self.api.CloseHandle(self.handle)
            self.handle = None

    def release(self):
        self.limits.basic.flags = 0
        if not self.api.SetInformationJobObject(
            self.handle, 9, ctypes.byref(self.limits), ctypes.sizeof(self.limits)
        ):
            raise ctypes.WinError(ctypes.get_last_error())


def _check_wait_disposition():
    if signal.getsignal(signal.SIGCHLD) != signal.SIG_DFL:
        raise CleanupFailed("POSIX process ownership requires default SIGCHLD and exclusive wait custody")


@lru_cache(maxsize=1)
def _darwin_waitid():
    # macOS has waitid in libSystem, but Python exposed it only in 3.13.
    # Use the public Darwin sys/signal.h siginfo_t and sys/wait.h values
    # for the project's Python 3.11 and 3.12 interpreters.
    class Siginfo(ctypes.Structure):
        _fields_ = [
            ("si_signo", ctypes.c_int),
            ("si_errno", ctypes.c_int),
            ("si_code", ctypes.c_int),
            ("si_pid", ctypes.c_int),
            ("si_uid", ctypes.c_uint),
            ("si_status", ctypes.c_int),
            ("si_addr", ctypes.c_void_p),
            ("si_value", ctypes.c_void_p),  # sigval union has pointer size/alignment
            ("si_band", ctypes.c_long),
            ("_pad", ctypes.c_ulong * 7),
        ]

    waitid = ctypes.CDLL("/usr/lib/libSystem.B.dylib", use_errno=True).waitid
    waitid.argtypes = (ctypes.c_int, ctypes.c_uint, ctypes.POINTER(Siginfo), ctypes.c_int)
    waitid.restype = ctypes.c_int

    def read_status(pid):
        info = Siginfo()
        # P_PID, WNOHANG | WEXITED | WNOWAIT.
        if waitid(1, pid, ctypes.byref(info), os.WNOHANG | 0x04 | 0x20) != 0:
            error = ctypes.get_errno()
            raise OSError(error, os.strerror(error))
        return _decode_exit_status(info, exited=1, killed=2, dumped=3)

    return read_status


def _decode_exit_status(info, *, exited, killed, dumped):
    if info is None or info.si_pid == 0:
        return None
    if info.si_code == exited:
        return info.si_pid, info.si_status
    if info.si_code in (killed, dumped):
        return info.si_pid, -info.si_status
    raise CleanupFailed(f"unexpected wait status for process {info.si_pid}")


def _exit_status(pid):
    if sys.platform == "darwin" and not hasattr(os, "waitid"):
        return _darwin_waitid()(pid)
    info = os.waitid(os.P_PID, pid, os.WEXITED | os.WNOHANG | os.WNOWAIT)
    return _decode_exit_status(info, exited=os.CLD_EXITED, killed=os.CLD_KILLED, dumped=os.CLD_DUMPED)


def _check_posix_support():
    python_waitid = all(
        hasattr(os, name) for name in (
            "waitid", "P_PID", "WEXITED", "WNOHANG", "WNOWAIT", "CLD_EXITED", "CLD_KILLED", "CLD_DUMPED",
        )
    )
    native_darwin = sys.platform == "darwin" and not hasattr(os, "waitid")
    if not hasattr(signal, "SIGCHLD") or not hasattr(os, "killpg") or not (python_waitid or native_darwin):
        raise ValueError("POSIX process ownership requires waitid(WNOWAIT) and killpg")
    _check_wait_disposition()
    try:
        # Our own PID is never waitable. ECHILD confirms this host supports
        # the required waitid options before starting a command.
        _exit_status(os.getpid())
    except ChildProcessError:
        return
    except (AttributeError, OSError) as error:
        raise CleanupFailed(f"cannot initialize POSIX wait custody: {error}") from error
    raise CleanupFailed("unexpected waitid result for the current PID")


def _linux_fork_count():
    # A procfs walk is not itself a snapshot. A fork could put a child behind
    # the walk's cursor, so only use a census bracketed by a stable fork count.
    with open("/proc/stat", "rb") as stream:
        for row in stream:
            if row.startswith(b"processes "):
                return int(row.split()[1])
    raise ValueError("/proc/stat does not expose the fork count")


def _linux_proc_usable():
    with open("/proc/self/status", "rb") as stream:
        namespace_pids = next((row.split()[1:] for row in stream if row.startswith(b"NSpid:")), [])
    if namespace_pids != [str(os.getpid()).encode()]:
        return False
    proc_root = False
    for row in Path("/proc/self/mountinfo").read_bytes().splitlines():
        mount, filesystem = row.split(b" - ", 1)
        fields = mount.split()
        target = fields[4]
        if target == b"/proc":
            if proc_root or fields[3] != b"/":
                return False
            fs, _, options = filesystem.split()
            if fs != b"proc" or any(
                opt.startswith(b"hidepid=") and opt not in (b"hidepid=0", b"hidepid=off")
                for opt in options.split(b",")
            ):
                return False
            proc_root = True
        elif target.startswith(b"/proc/"):
            # An overmount must not mask a PID, its stat, or the proof inputs.
            first = target.split(b"/")[2]
            if first.isdigit() or first in (b"self", b"stat"):
                return False
    return proc_root


def _linux_group_stopped(pgid, deadline):
    try:
        if not _linux_proc_usable():
            return False
        before = _linux_fork_count()
        found_group = False
        with os.scandir("/proc") as entries:
            for entry in entries:
                if time.monotonic() >= deadline:
                    return False
                if not entry.name.isascii() or not entry.name.isdecimal():
                    continue
                try:
                    stat = Path(entry.path, "stat").read_bytes().rsplit(b")", 1)[1].split()
                except (FileNotFoundError, ProcessLookupError):
                    continue
                if int(stat[3]) != pgid:  # session ID; only this session can join the original group
                    continue
                # A zombie thread-group leader can still have running threads.
                # A live member of this session in another group could join the
                # original group during the walk. Do not infer absence then.
                if stat[0] not in (b"Z", b"X") or int(stat[17]) != 1:
                    return False
                found_group |= int(stat[2]) == pgid
        return found_group and _linux_fork_count() == before
    except (OSError, ValueError, IndexError):
        return False


def _confirm_posix_group_exit(pgid, deadline):
    # After reaping the anchor this phase only probes, never signals. A
    # recycled live group could delay success but is not a cleanup target.
    while True:
        try:
            os.killpg(pgid, 0)
        except ProcessLookupError:
            return
        except PermissionError:
            pass
        # A Linux orphan zombie can keep killpg(0) positive even after
        # all execution has finished.
        if sys.platform == "linux" and _linux_group_stopped(pgid, deadline):
            return
        remaining = deadline - time.monotonic()
        if remaining <= 0:
            raise CleanupFailed(f"owned process group {pgid} still has unconfirmed exits")
        time.sleep(min(0.02, remaining))


class _PosixOwnedProcess(subprocess.Popen):
    """Expose Popen exit/output normally while retaining the waitable leader."""

    _anchor_released = False

    def __init__(self, *args, start_new_session, **kwargs):
        if start_new_session is not True:
            raise ValueError("owned POSIX processes must start a new session")
        super().__init__(*args, start_new_session=True, **kwargs)

    def _observe_exit_locked(self):
        _check_wait_disposition()
        try:
            status = _exit_status(self.pid)
        except OSError as error:
            raise CleanupFailed(f"cannot confirm wait custody of process group {self.pid}: {error}") from error
        if status is not None:
            pid, code = status
            if pid != self.pid:
                raise CleanupFailed(f"unexpected wait identity for process group {self.pid}")
            self.returncode = code
        return status is not None

    def _internal_poll(self, _deadstate=None):
        if (self.returncode is None or _deadstate is not None) and self._waitpid_lock.acquire(False):
            try:
                if not self._anchor_released:
                    if _deadstate is not None:
                        # Popen's destructor (and its later _active cleanup):
                        # the owner is gone, so only reap this child when ready;
                        # never send a group signal or claim cleanup here.
                        try:
                            pid, status = os.waitpid(self.pid, os.WNOHANG)
                        except OSError:
                            self._anchor_released = True
                            if self.returncode is None:
                                self.returncode = _deadstate
                        else:
                            if pid == self.pid:
                                self._anchor_released = True
                                if self.returncode is None:
                                    self._handle_exitstatus(status)
                    elif self.returncode is None:
                        self._observe_exit_locked()
            finally:
                self._waitpid_lock.release()
        return self.returncode

    def _wait(self, timeout):
        deadline = None if timeout is None else time.monotonic() + timeout
        delay = 0.001
        while (code := self._internal_poll()) is None:
            remaining = None if deadline is None else deadline - time.monotonic()
            if remaining is not None and remaining <= 0:
                raise subprocess.TimeoutExpired(self.args, timeout)
            time.sleep(delay if remaining is None else min(delay, remaining))
            delay = min(delay * 2, 0.05)
        return code

    def send_signal(self, sig):
        # Serialize direct Popen signals with the final reap too.
        with self._waitpid_lock:
            if not self._anchor_released and self.returncode is None and not self._observe_exit_locked():
                try:
                    os.kill(self.pid, sig)
                except ProcessLookupError:
                    pass

    def finish_owned(self, deadline, *, preserve):
        """Stop the original group while its leader's PID is still reserved."""
        with self._waitpid_lock:
            if self._anchor_released:
                return
            # Validate wait custody even if Popen already reported a return code.
            self._observe_exit_locked()
            if not preserve:
                try:
                    os.killpg(self.pid, signal.SIGKILL)
                except (ProcessLookupError, PermissionError):
                    # Neither result is proof of group exit. Confirm it below.
                    pass
        self.wait(timeout=max(0, deadline - time.monotonic()))
        with self._waitpid_lock:
            _check_wait_disposition()
            pid, _ = os.waitpid(self.pid, os.WNOHANG)
            if pid != self.pid:
                raise CleanupFailed(f"could not reap owned process {self.pid}")
            self._anchor_released = True
        if not preserve:
            _confirm_posix_group_exit(self.pid, deadline)


@contextlib.contextmanager
def owned_process(args, *, preserve_descendants_on_success=False, on_spawn=None, on_spawn_error=None,
                  job_name=None, on_job_ready=None, on_job_stopped=None,
                  require_descendant_containment=False, **kwargs):
    """Yield the primary; confirm exit of its job or original POSIX group."""
    if require_descendant_containment and os.name != "nt":
        raise ValueError("full descendant containment is unavailable on POSIX; cleanup is process-group-only")
    if preserve_descendants_on_success and subprocess.PIPE in (kwargs.get("stdout"), kwargs.get("stderr")):
        raise ValueError("preserving descendants requires stdout/stderr without captured pipes")
    if os.name != "nt":
        _check_posix_support()
    job = WindowsJob(name=job_name) if os.name == "nt" else None
    process = None
    preserve = False
    try:
        kwargs.pop("start_new_session", None)
        flags = kwargs.pop("creationflags", 0)
        try:
            launch = subprocess.Popen if job else _PosixOwnedProcess
            process = launch(
                args,
                start_new_session=os.name != "nt",
                creationflags=(flags | 0x4 | subprocess.CREATE_NO_WINDOW) if job else flags,
                **kwargs,
            )
        except OSError:
            if on_spawn_error is not None:
                on_spawn_error()
            raise
        if job:
            try:
                job.assign_and_resume(process, before_resume=(
                    (lambda: on_job_ready(job)) if on_job_ready is not None else None
                ))
            except BaseException:
                process.kill()
                process.wait(timeout=5)
                raise
            process._codex_owned_job = job
        # Callback errors still pass through process-tree cleanup. A failed Job
        # assignment has no no-start receipt: possible creation remains spent.
        if on_spawn is not None:
            on_spawn(process)
        yield process
        # Git may start a persistent FSMonitor daemon. Only an explicitly opted-in,
        # successful command may leave descendants; exceptions still clean up.
        preserve = preserve_descendants_on_success and process.poll() == 0
    finally:
        deadline = time.monotonic() + 15
        try:
            if process is not None:
                if preserve:
                    if job:
                        job.release()
                elif job:
                    job.stop(deadline)
                if job:
                    process.wait(timeout=max(0.01, deadline - time.monotonic()))
                else:
                    process.finish_owned(deadline, preserve=preserve)
        except (OSError, subprocess.SubprocessError) as error:
            raise CleanupFailed(
                f"cleanup_failed for process {process.pid if process else 'unstarted'}"
            ) from error
        finally:
            try:
                if job and on_job_stopped is not None:
                    on_job_stopped(job)
            finally:
                if job:
                    job.close()


def run_owned(
    args,
    *,
    timeout=None,
    check=False,
    capture_output=False,
    prepare_sccache=False,
    on_poll=None,
    **kwargs,
):
    """Run once; settle the job or POSIX group before draining terminal output.

    Timeout/cancellation exceptions retain captured ``output`` and ``stderr``.
    They remain failures even when cleanup successfully closes both pipes.
    """
    check_operation()
    if prepare_sccache:
        # Retain the legacy caller flag, but never contact or start a cache
        # daemon for managed builds. Run the original command exactly once.
        inherited = os.environ if kwargs.get("env") is None else kwargs["env"]
        kwargs["env"] = {**inherited, **direct_compiler_env(inherited)}
        check_operation()
    if capture_output:
        kwargs.update(stdout=subprocess.PIPE, stderr=subprocess.PIPE)
    drain_after_cleanup = False
    failure = None
    process = None
    try:
        with owned_process(args, **kwargs) as process:
            deadline = time.monotonic() + timeout if timeout else None
            while True:
                check_operation()
                if on_poll is not None:
                    on_poll()
                remaining = deadline - time.monotonic() if deadline else None
                if remaining is not None and remaining <= 0:
                    raise subprocess.TimeoutExpired(args, timeout)
                try:
                    stdout, stderr = process.communicate(
                        timeout=min(0.1, remaining) if remaining is not None else 0.1
                    )
                    break
                except subprocess.TimeoutExpired:
                    if process.poll() is not None:
                        # communicate waits for pipe EOF, not just primary exit.
                        # Finish owned cleanup before draining inherited pipes.
                        drain_after_cleanup = True
                        break
    except (
        subprocess.TimeoutExpired,
        CancelledError,
        TimeoutError,
        KeyboardInterrupt,
    ) as error:
        if process is None:
            raise
        # The context has confirmed owned cleanup. Finish the existing readers,
        # retaining diagnostics even on Windows where TimeoutExpired has none.
        failure = error
        drain_after_cleanup = True
    if drain_after_cleanup:
        try:
            stdout, stderr = process.communicate(timeout=5)
        except subprocess.TimeoutExpired as error:
            raise CleanupFailed(
                "owned output pipes did not close after process cleanup"
            ) from error
    if failure is not None:
        failure.output, failure.stderr = stdout, stderr
        raise failure
    result = subprocess.CompletedProcess(args, process.returncode, stdout, stderr)
    if check:
        result.check_returncode()
    return result


def check_output_owned(args, **kwargs):
    return run_owned(args, stdout=subprocess.PIPE, check=True, **kwargs).stdout


@dataclass(frozen=True)
class FiniteResult:
    args: tuple[str, ...]
    cwd: str
    status: str
    returncode: int
    elapsed: float
    stdout: str
    output_truncated: bool


def run_finite(
    args,
    *,
    timeout=3600,
    output_limit=65536,
    observe=None,
    stderr=subprocess.STDOUT,
    **kwargs,
):
    """Own a finite command, draining chunks without retaining a full transcript.

    `observe` receives decoded chunks before diagnostic-tail truncation. Full logs
    are deliberately not persisted; callers must reject truncated machine output.
    The deadline covers the primary command. Once it exits, the job or POSIX
    group is settled before the remaining output is drained. Capture uses one
    buffered binary pipe; stderr can be merged, inherited, or redirected.
    """
    if timeout <= 0 or output_limit <= 0:
        raise ValueError("timeout and output_limit must be positive")
    if stderr == subprocess.PIPE:
        raise ValueError("run_finite requires stderr to be merged, inherited, or redirected")
    if (
        kwargs.get("text")
        or kwargs.get("universal_newlines")
        or kwargs.get("encoding") is not None
        or kwargs.get("errors") is not None
        or kwargs.get("bufsize") == 0
    ):
        raise ValueError("run_finite requires buffered binary output")
    started = time.monotonic()
    tail = bytearray()
    total = 0
    status, code = "failed", 1
    chunks = queue.Queue(maxsize=16)
    stop = threading.Event()
    reader = None
    process = None
    reader_error = None
    decoder = codecs.getincrementaldecoder("utf-8")("replace")
    observing = True

    def consume(chunk):
        nonlocal total, observing
        if chunk:
            total += len(chunk)
            tail.extend(chunk)
            del tail[:-output_limit]
        if observe is not None and observing:
            try:
                observe(decoder.decode(chunk, final=not chunk))
            except BaseException:
                observing = False
                raise

    def drain(pipe):
        nonlocal reader_error
        try:
            while not stop.is_set():
                chunk = pipe.read1(8192)
                while not stop.is_set():
                    try:
                        chunks.put(chunk, timeout=0.05)
                        break
                    except queue.Full:
                        pass
                if not chunk:
                    break
        except BaseException as error:
            reader_error = error
        finally:
            try:
                pipe.close()
            except BaseException as error:
                if reader_error is None:
                    reader_error = error

    try:
        check_operation()
        with owned_process(
            args, stdout=subprocess.PIPE, stderr=stderr, **kwargs
        ) as process:
            reader = threading.Thread(target=drain, args=(process.stdout,), daemon=True)
            reader.start()
            while process.poll() is None:
                check_operation()
                if reader_error is not None:
                    break
                if time.monotonic() - started >= timeout:
                    status, code = "timed_out", 124
                    break
                try:
                    chunk = chunks.get(timeout=0.05)
                except queue.Empty:
                    continue
                consume(chunk)
            else:
                code = process.wait()
                status = "passed" if code == 0 else "failed"
    except (KeyboardInterrupt, CancelledError, TimeoutError) as error:
        status, code = (
            ("timed_out", 124)
            if isinstance(error, TimeoutError)
            else ("cancelled", 130)
        )
    except OSError as error:
        if process is not None:
            raise
        status, code = (
            "could_not_start",
            127 if isinstance(error, FileNotFoundError) else 1,
        )
        diagnostic = str(error).encode("utf-8")
        total = len(diagnostic)
        tail = bytearray(diagnostic[-output_limit:])
    finally:
        if reader is not None:
            # owned_process has settled the job or group. Drain the bounded
            # queue before stopping its producer;
            # otherwise timeout/cancellation can discard the final diagnostic.
            drain_deadline = time.monotonic() + 5
            try:
                while reader.is_alive() or not chunks.empty():
                    if time.monotonic() >= drain_deadline:
                        raise CleanupFailed("owned output reader did not stop")
                    try:
                        consume(chunks.get(timeout=0.05))
                    except queue.Empty:
                        continue
            finally:
                stop.set()
                reader.join(timeout=max(0, drain_deadline - time.monotonic()))
                if reader.is_alive():
                    raise CleanupFailed("owned output reader did not stop")
    if reader_error is not None:
        failure = CleanupFailed(
            f"output capture failed after {total} bytes: {reader_error}"
        )
        failure.stdout = tail.decode("utf-8", "replace")
        failure.returncode = code
        raise failure from reader_error
    return FiniteResult(
        tuple(args),
        str(kwargs.get("cwd", os.getcwd())),
        status,
        code,
        time.monotonic() - started,
        tail.decode("utf-8", "replace").replace("\r\n", "\n").replace("\r", "\n"),
        total > output_limit,
    )


def _cancel_after_exit(pid, owned):
    from ctypes import wintypes as w

    api = ctypes.WinDLL("kernel32", use_last_error=True)
    api.OpenProcess.argtypes = [w.DWORD, w.BOOL, w.DWORD]
    api.OpenProcess.restype = w.HANDLE
    api.WaitForSingleObject.argtypes = [w.HANDLE, w.DWORD]
    api.WaitForSingleObject.restype = w.DWORD
    handle = api.OpenProcess(0x00100000, False, pid)  # SYNCHRONIZE
    if handle:
        api.WaitForSingleObject(handle, 0xFFFFFFFF)  # INFINITE
    owned.cancelled.set()


def main(argv=None):
    """Run one command in an owned Windows job or POSIX process group."""
    parser = argparse.ArgumentParser(description=main.__doc__)
    parser.add_argument(
        "--parent-pid",
        type=int,
        help="Windows: stop the command's tree once this process exits.",
    )
    parser.add_argument(
        "--prepare-sccache",
        action="store_true",
        help="Initialize a configured shared sccache before the owned command.",
    )
    parser.add_argument(
        "--cargo-resources", action="store_true",
        help="Use the shared Windows managed-build CPU/memory budget.",
    )
    parser.add_argument("--cargo-cold", action="store_true")
    parser.add_argument("--cargo-resource-no-wait", action="store_true")
    parser.add_argument("--lane-wait-ms", type=float, default=0.0)
    parser.add_argument(
        "--cleanup-failed-marker",
        type=Path,
        help="Write this file if exit of the owned job or original process group cannot be confirmed.",
    )
    parser.add_argument(
        "--command-json",
        type=Path,
        help="Read a UTF-8 JSON array containing the executable and its literal argv.",
    )
    parser.add_argument("command", nargs=argparse.REMAINDER)
    args = parser.parse_args(argv)
    command = args.command[1:] if args.command[:1] == ["--"] else args.command
    if args.command_json is not None:
        if args.command:
            parser.error("--command-json cannot be combined with positional arguments")
        try:
            command = json.loads(args.command_json.read_text(encoding="utf-8"))
        except (OSError, UnicodeError, ValueError) as error:
            parser.error(f"could not read --command-json: {error}")
        if (
            not isinstance(command, list)
            or not command
            or not all(isinstance(arg, str) and "\x00" not in arg for arg in command)
            or not command[0]
        ):
            parser.error("--command-json must contain a nonempty string executable followed by string arguments")
    elif not command:
        parser.error("a command is required after --")
    with operation() as owned:
        if args.parent_pid is not None:
            threading.Thread(
                target=_cancel_after_exit, args=(args.parent_pid, owned), daemon=True
            ).start()
        try:
            runner = run_owned
            resource_options = {}
            if args.cargo_resources:
                from scripts.build.cargo_resources import run_build, BuildResourcesBusy
                runner = run_build
                resource_options = {"cold": args.cargo_cold, "lane_wait_ms": args.lane_wait_ms,
                                    "wait": not args.cargo_resource_no_wait}
            return runner(
                command,
                stdout=sys.stdout,
                stderr=sys.stderr,
                prepare_sccache=args.prepare_sccache,
                **resource_options,
            ).returncode
        except CleanupFailed:
            if args.cleanup_failed_marker is not None:
                args.cleanup_failed_marker.write_text(
                    "Process cleanup was not confirmed; inspect descendants "
                    "before removing this quarantine.\n"
                )
            raise
        except CancelledError:
            # The parent is gone and run_owned has already stopped the tree.
            return 1
        except RuntimeError as error:
            if args.cargo_resources and isinstance(error, BuildResourcesBusy):
                print(json.dumps({"kind": "codex_rust_admission_v1", "status": "busy",
                    "exit_code": 75, "resource": "global_build_budget", "validation_status": "pending",
                    "executed": False, "queued": False, "automatic_retry": False,
                    "automatic_resume": False, "pending_command": command}), file=sys.stderr)
                return 75
            raise


if __name__ == "__main__":
    sys.exit(main())
