"""Windows Job ownership for a bounded Git acquisition."""

from __future__ import annotations

import ctypes
from ctypes import wintypes
import os
import subprocess
import sys
import tempfile
import time

_JOB_EXTENDED_LIMIT_INFORMATION = 9
_JOB_LIMIT_KILL_ON_JOB_CLOSE = 0x00002000
_JOB_NOT_ADMITTED = 73


class _BasicLimits(ctypes.Structure):
    _fields_ = [
        ("per_process_user_time", ctypes.c_longlong),
        ("per_job_user_time", ctypes.c_longlong),
        ("flags", wintypes.DWORD),
        ("min_working_set", ctypes.c_size_t),
        ("max_working_set", ctypes.c_size_t),
        ("active_process_limit", wintypes.DWORD),
        ("affinity", ctypes.c_size_t),
        ("priority_class", wintypes.DWORD),
        ("scheduling_class", wintypes.DWORD),
    ]


class _IoCounters(ctypes.Structure):
    _fields_ = [(name, ctypes.c_ulonglong) for name in (
        "read_count", "write_count", "other_count",
        "read_bytes", "write_bytes", "other_bytes",
    )]


class _ExtendedLimits(ctypes.Structure):
    _fields_ = [
        ("basic", _BasicLimits),
        ("io", _IoCounters),
        ("process_memory_limit", ctypes.c_size_t),
        ("job_memory_limit", ctypes.c_size_t),
        ("peak_process_memory", ctypes.c_size_t),
        ("peak_job_memory", ctypes.c_size_t),
    ]


def _kernel():
    kernel = ctypes.WinDLL("kernel32", use_last_error=True)
    signatures = (
        ("CreateJobObjectW", (ctypes.c_void_p, wintypes.LPCWSTR), wintypes.HANDLE),
        ("SetInformationJobObject", (
            wintypes.HANDLE, ctypes.c_int, ctypes.c_void_p, wintypes.DWORD,
        ), wintypes.BOOL),
        ("AssignProcessToJobObject", (wintypes.HANDLE, wintypes.HANDLE), wintypes.BOOL),
        ("GetCurrentProcess", (), wintypes.HANDLE),
        ("CloseHandle", (wintypes.HANDLE,), wintypes.BOOL),
    )
    for name, args, result in signatures:
        fn = getattr(kernel, name)
        fn.argtypes = args
        fn.restype = result
    return kernel


def _new_job(kernel):
    job = kernel.CreateJobObjectW(None, None)
    if not job:
        raise OSError(f"Git was not started: cannot create a Windows Job Object: "
                      f"{ctypes.WinError(ctypes.get_last_error())}")
    limits = _ExtendedLimits()
    limits.basic.flags = _JOB_LIMIT_KILL_ON_JOB_CLOSE
    if kernel.SetInformationJobObject(
        job, _JOB_EXTENDED_LIMIT_INFORMATION, ctypes.byref(limits), ctypes.sizeof(limits)
    ):
        return job
    error = ctypes.WinError(ctypes.get_last_error())
    if not kernel.CloseHandle(job):
        raise ctypes.WinError(ctypes.get_last_error()) from error
    raise OSError(f"Git was not started: cannot configure Windows Job containment: {error}")


def run_in_job(args, stdout, stderr, env, timeout: float) -> int:
    """Run Git under an owned job; refuse to launch without containment."""
    deadline = time.monotonic() + timeout
    kernel = _kernel()
    job = _new_job(kernel)
    owner = None
    try:
        with tempfile.TemporaryDirectory(prefix="skill-git-") as work_dir:
            result_path = os.path.join(work_dir, "git-exit")
            # Only the short-lived Python worker inherits the job handle. It
            # joins the job before any Git code runs and closes its copy first.
            os.set_handle_inheritable(job, True)
            startup = subprocess.STARTUPINFO(lpAttributeList={"handle_list": [job]})
            try:
                owner = subprocess.Popen(
                    [sys.executable, "-I", "-S", __file__, str(job), result_path, *args],
                    stdin=subprocess.DEVNULL, stdout=stdout, stderr=stderr,
                    startupinfo=startup, close_fds=True, env=env,
                )
                os.set_handle_inheritable(job, False)
                result = owner.wait(timeout=max(0, deadline - time.monotonic()))
                if result == _JOB_NOT_ADMITTED:
                    raise OSError(
                        "Git was not started: Windows refused process containment; "
                        "use ZIP installation where available"
                    )
                if result != 0:
                    raise OSError(f"Git job worker exited with status {result}")
                with open(result_path, encoding="ascii") as status:
                    return int(status.read())
            except subprocess.TimeoutExpired:
                raise subprocess.TimeoutExpired(args, timeout) from None
            finally:
                # Closing the last handle kills admitted Git descendants even
                # after Git has exited. If the worker never joined, stop only
                # that owned process before releasing its temporary output.
                closed = kernel.CloseHandle(job)
                close_error = 0 if closed else ctypes.get_last_error()
                if closed:
                    job = None
                if owner is not None and owner.returncode is None:
                    owner.kill()
                    owner.wait()
                if not closed:
                    raise ctypes.WinError(close_error)
    finally:
        if job is not None:
            kernel.CloseHandle(job)


def _worker(job_number: str, result_path: str, *args: str) -> int:
    kernel = _kernel()
    job = int(job_number)
    admitted = kernel.AssignProcessToJobObject(job, kernel.GetCurrentProcess())
    if not kernel.CloseHandle(job):
        raise ctypes.WinError(ctypes.get_last_error())
    if not admitted:
        return _JOB_NOT_ADMITTED
    result = subprocess.run(args, stdin=subprocess.DEVNULL)
    with open(result_path, "w", encoding="ascii") as status:
        status.write(str(result.returncode))
    return 0


if __name__ == "__main__":
    raise SystemExit(_worker(*sys.argv[1:]))
