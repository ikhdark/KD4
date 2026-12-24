"""Own a command through completion and bounded cleanup.

A Windows Job Object contains descendants even if they change process groups.
Callers must let the owner reap the primary process.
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
import math
import os
import queue
import subprocess
import sys
import threading
import time
from concurrent.futures import CancelledError, ThreadPoolExecutor
from contextvars import ContextVar, copy_context
from dataclasses import dataclass
from pathlib import Path

from scripts.build.rust_tool_env import compiler_creation_flags, direct_compiler_env

# The PowerShell entrypoint executes this file directly. Resource admission
# imports this owner too: share cancellation context and exception identities.
if __name__ == "__main__":
    sys.modules["scripts.common.process_owner"] = sys.modules[__name__]


def _validate_timeout(timeout, *, optional=False):
    if optional and timeout is None:
        return
    if timeout is None or not math.isfinite(timeout) or timeout <= 0:
        requirement = "a finite positive number of seconds"
        if optional:
            requirement = f"None or {requirement}"
        raise ValueError(f"timeout must be {requirement}")


class _OperationCancellation:
    def __init__(self):
        self.event = threading.Event()
        self.error = None
        self.lock = threading.Lock()


class Operation:
    def __init__(self, timeout=None, *, parent=None):
        _validate_timeout(timeout, optional=True)
        self.deadline = None if timeout is None else time.monotonic() + timeout
        self._cancellation = _OperationCancellation() if parent is None else parent._cancellation
        if parent is not None and parent.deadline is not None:
            self.deadline = parent.deadline if self.deadline is None else min(
                parent.deadline, self.deadline
            )
        self.cancelled = self._cancellation.event

    @property
    def error(self):
        return self._cancellation.error

    def cancel_after_failure(self, error):
        with self._cancellation.lock:
            already_cancelled = isinstance(error, CancelledError) and self.cancelled.is_set()
            if self.error is None and not already_cancelled:
                self._cancellation.error = error
            self.cancelled.set()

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
    """Share cancellation; a finite positive timeout can only tighten a parent deadline."""
    current = _operation.get()
    if current is not None and timeout is None:
        yield current
        return
    scope = Operation(timeout, parent=current)
    token = _operation.set(scope)
    try:
        yield scope
    finally:
        _operation.reset(token)


class OwnedThreadPoolExecutor(ThreadPoolExecutor):
    def __enter__(self):
        self.scope = operation()
        self.operation = self.scope.__enter__()
        return super().__enter__()

    def submit(self, fn, /, *args, **kwargs):
        context = copy_context()
        scope = self.operation
        current = _operation.get()
        if (
            current is not None
            and current._cancellation is scope._cancellation
            and current.deadline is not None
            and (scope.deadline is None or current.deadline < scope.deadline)
        ):
            # Keep a tighter scope when this work starts on another thread,
            # including when its deadline expired while the work was queued.
            scope = current

        def execute():
            token = _operation.set(scope)
            try:
                scope.check()
                return fn(*args, **kwargs)
            except BaseException as error:
                scope.cancel_after_failure(error)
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


def _add_note(error, note):
    if hasattr(error, "add_note"):
        error.add_note(note)
    else:  # Python 3.10: retain the detail without replacing the original error.
        error.__dict__.setdefault("__notes__", []).append(note)


def _cleanup_failure(message, primary=None, *, returncode=None):
    failure = CleanupFailed(message)
    failure.primary_error = primary
    failure.returncode = returncode
    if primary is not None:
        _add_note(failure, f"primary failure: {type(primary).__name__}: {primary}")
    if returncode is not None:
        _add_note(failure, f"primary process exit before cleanup: {returncode}")
    return failure


@contextlib.contextmanager
def retain_primary_failure(primary, label):
    """Report a secondary observation or publication error without replacing the primary."""
    try:
        yield
    except Exception as error:
        if primary is None:
            raise
        _add_note(primary, f"{label} also failed: {type(error).__name__}: {error}")


class WindowsJob:
    def __init__(self, name=None, *, below_normal=False):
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
        if below_normal:
            # A shim can launch a child with an image-specific priority default.
            # Keep the whole owned batch below normal, not just its first process.
            limits.basic.flags |= 0x20  # JOB_OBJECT_LIMIT_PRIORITY_CLASS
            limits.basic.priority = subprocess.BELOW_NORMAL_PRIORITY_CLASS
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


def _no_window_flag():
    """CREATE_NO_WINDOW only for an owner without a console of its own.

    The flag gives the child a separate hidden console, and Windows drops the
    child's writes to an inherited console handle, so Cargo progress and
    diagnostics vanished from the caller's terminal. A child that shares the
    owner's console creates no window either.
    """
    console_window = ctypes.WinDLL("kernel32", use_last_error=True).GetConsoleWindow
    console_window.argtypes, console_window.restype = [], ctypes.c_void_p
    return 0 if console_window() else subprocess.CREATE_NO_WINDOW


@contextlib.contextmanager
def owned_process(args, *, preserve_descendants_on_success=False, on_spawn=None, on_spawn_error=None,
                  job_name=None, on_job_ready=None, on_job_stopped=None,
                  require_descendant_containment=False, **kwargs):
    """Yield the primary and confirm exit of its containing Windows job."""
    if os.name != "nt":
        raise ValueError("owned process execution requires Windows")
    if preserve_descendants_on_success and subprocess.PIPE in (kwargs.get("stdout"), kwargs.get("stderr")):
        raise ValueError("preserving descendants requires stdout/stderr without captured pipes")
    flags = kwargs.pop("creationflags", 0)
    job = WindowsJob(name=job_name, below_normal=bool(flags & subprocess.BELOW_NORMAL_PRIORITY_CLASS))
    process = None
    preserve = False
    try:
        kwargs.pop("start_new_session", None)
        try:
            process = subprocess.Popen(
                args,
                creationflags=flags | 0x4 | _no_window_flag(),
                **kwargs,
            )
        except OSError as primary:
            if on_spawn_error is not None:
                with retain_primary_failure(primary, "spawn-error callback"):
                    on_spawn_error()
            raise
        try:
            job.assign_and_resume(process, before_resume=(
                (lambda: on_job_ready(job)) if on_job_ready is not None else None
            ))
        except BaseException as primary:
            try:
                process.kill()
                process.wait(timeout=5)
            except (OSError, subprocess.SubprocessError) as error:
                raise _cleanup_failure(
                    f"cleanup_failed after assignment/setup for process {process.pid}", primary
                ) from error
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
        primary = sys.exc_info()[1]
        deadline = time.monotonic() + 15
        child_exit = None
        try:
            if process is not None:
                if not isinstance(primary, CleanupFailed):
                    with contextlib.suppress(OSError):
                        child_exit = process.poll()
                if preserve:
                    job.release()
                else:
                    job.stop(deadline)
                process.wait(timeout=max(0.01, deadline - time.monotonic()))
        except (CleanupFailed, OSError, subprocess.SubprocessError) as error:
            raise _cleanup_failure(
                f"cleanup_failed for process {process.pid if process else 'unstarted'}",
                primary, returncode=child_exit,
            ) from error
        finally:
            try:
                if on_job_stopped is not None:
                    try:
                        with retain_primary_failure(sys.exc_info()[1] or primary, "terminal Job observation"):
                            on_job_stopped(job)
                    except Exception as error:
                        if child_exit is not None:
                            error.returncode = child_exit
                        raise
            finally:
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
    """Run once; settle the Windows job before draining terminal output.

    ``timeout`` is a finite positive number of seconds, or ``None`` for no
    command-specific deadline. An active operation's deadline still applies.
    Timeout/cancellation exceptions retain captured ``output`` and ``stderr``.
    They remain failures even when cleanup successfully closes both pipes.
    """
    _validate_timeout(timeout, optional=True)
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
    child_exit = None
    try:
        with owned_process(args, **kwargs) as process:
            deadline = None if timeout is None else time.monotonic() + timeout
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
                    child_exit = process.poll()
                    if child_exit is not None:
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
            raise _cleanup_failure(
                "owned output pipes did not close after process cleanup", failure, returncode=child_exit,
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
    A finite positive timeout covers the primary command. Once it exits, the
    Windows job is settled before the remaining output is drained. Capture uses one
    buffered binary pipe; stderr can be merged, inherited, or redirected.
    """
    _validate_timeout(timeout)
    if output_limit <= 0:
        raise ValueError("output_limit must be positive")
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
    """Run one command in an owned Windows job."""
    parser = argparse.ArgumentParser(description=main.__doc__)
    parser.add_argument(
        "--parent-pid",
        type=int,
        help="Windows: stop the command's tree once this process exits.",
    )
    parser.add_argument(
        "--prepare-sccache",
        action="store_true",
        help="Compatibility flag: bypass shared sccache without starting its daemon; keep explicit non-sccache wrappers.",
    )
    parser.add_argument(
        "--cargo-resources", action="store_true",
        help="Use the shared Windows managed-build CPU/memory budget.",
    )
    parser.add_argument("--cargo-cold", action="store_true")
    parser.add_argument("--lane-wait-ms", type=float, default=0.0)
    parser.add_argument(
        "--cleanup-failed-marker",
        type=Path,
        help="Write this file if exit of the owned Windows job cannot be confirmed.",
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
            program = Path(command[0]).stem.casefold()
            direct_cargo = False
            if not args.cargo_resources and os.name == "nt" and program == "cargo":
                from scripts.build.cargo_resources import (
                    _DIRECT_CARGO_BUILDS,
                    _DIRECT_CARGO_SHORTHANDS,
                    _direct_cargo_subcommand_index,
                )

                index = _direct_cargo_subcommand_index(command)
                if index is not None:
                    name = command[index]
                    direct_cargo = _DIRECT_CARGO_SHORTHANDS.get(name, name) in _DIRECT_CARGO_BUILDS
            if args.cargo_resources or direct_cargo:
                # Direct build recipes always enter admission. Existing opt-in
                # callers also use this path for opaque wrappers and keep their
                # explicit cold/warm classification.
                from scripts.build.cargo_resources import run_build

                runner = run_build
                resource_options = {
                    "cold": args.cargo_cold or direct_cargo,
                    "lane_wait_ms": args.lane_wait_ms,
                    "direct_cargo": direct_cargo,
                }
            elif program in {"cargo", "rustup", "rustc", "rustdoc"}:
                from scripts.build.rust_build_status import _cargo_subcommand_index

                resource_options["creationflags"] = compiler_creation_flags(
                    command, _cargo_subcommand_index,
                )
            return runner(
                command,
                stdout=sys.stdout,
                stderr=sys.stderr,
                prepare_sccache=args.prepare_sccache,
                **resource_options,
            ).returncode
        except CleanupFailed as primary:
            if args.cleanup_failed_marker is not None:
                with retain_primary_failure(primary, "cleanup-failure marker publication"):
                    args.cleanup_failed_marker.write_text(
                        "Process cleanup was not confirmed; inspect descendants "
                        "before removing this quarantine.\n"
                    )
            raise
        except CancelledError:
            # The parent is gone and run_owned has already stopped the tree.
            return 1


if __name__ == "__main__":
    sys.exit(main())
