"""Create a suspended Windows subprocess in its owning Job before it can outlive the owner."""

from __future__ import annotations

import contextlib
import ctypes
import os
import subprocess
import sys
import warnings
from ctypes import wintypes as w
from functools import cmp_to_key

_CREATE_SUSPENDED = 0x4
_CREATE_UNICODE_ENVIRONMENT = 0x400
_EXTENDED_STARTUPINFO_PRESENT = 0x80000
_HANDLE_LIST = 0x20002
_JOB_LIST = 0x2000D


class _StartupInfoEx(ctypes.Structure):
    _fields_ = [
        ("cb", w.DWORD),
        ("lpReserved", w.LPWSTR),
        ("lpDesktop", w.LPWSTR),
        ("lpTitle", w.LPWSTR),
        ("dwX", w.DWORD),
        ("dwY", w.DWORD),
        ("dwXSize", w.DWORD),
        ("dwYSize", w.DWORD),
        ("dwXCountChars", w.DWORD),
        ("dwYCountChars", w.DWORD),
        ("dwFillAttribute", w.DWORD),
        ("dwFlags", w.DWORD),
        ("wShowWindow", w.WORD),
        ("cbReserved2", w.WORD),
        ("lpReserved2", w.LPVOID),
        ("hStdInput", w.HANDLE),
        ("hStdOutput", w.HANDLE),
        ("hStdError", w.HANDLE),
        ("lpAttributeList", w.LPVOID),
    ]


class _ProcessInfo(ctypes.Structure):
    _fields_ = [
        ("process", w.HANDLE), ("thread", w.HANDLE),
        ("pid", w.DWORD), ("tid", w.DWORD),
    ]


_api = ctypes.WinDLL("kernel32", use_last_error=True)
_api.CreateProcessW.argtypes = [
    w.LPCWSTR, w.LPWSTR, w.LPVOID, w.LPVOID, w.BOOL, w.DWORD, w.LPVOID, w.LPCWSTR,
    ctypes.POINTER(_StartupInfoEx), ctypes.POINTER(_ProcessInfo),
]
_api.CreateProcessW.restype = w.BOOL
_api.InitializeProcThreadAttributeList.argtypes = [
    w.LPVOID, w.DWORD, w.DWORD, ctypes.POINTER(ctypes.c_size_t),
]
_api.InitializeProcThreadAttributeList.restype = w.BOOL
_api.UpdateProcThreadAttribute.argtypes = [
    w.LPVOID, w.DWORD, ctypes.c_size_t, w.LPVOID, ctypes.c_size_t, w.LPVOID, w.LPVOID,
]
_api.UpdateProcThreadAttribute.restype = w.BOOL
_api.DeleteProcThreadAttributeList.argtypes = [w.LPVOID]
_api.DeleteProcThreadAttributeList.restype = None
_api.ResumeThread.argtypes = [w.HANDLE]
_api.ResumeThread.restype = w.DWORD
_api.CompareStringOrdinal.argtypes = [w.LPCWSTR, ctypes.c_int, w.LPCWSTR, ctypes.c_int, w.BOOL]
_api.CompareStringOrdinal.restype = ctypes.c_int


@contextlib.contextmanager
def _attributes(job, handles):
    # Windows borrows the arrays until the attribute list is deleted. The Job
    # participates in creation but must never be inherited by the child.
    values = {_JOB_LIST: (w.HANDLE * 1)(job)}
    if handles:
        values[_HANDLE_LIST] = (w.HANDLE * len(handles))(*handles)
    size = ctypes.c_size_t()
    _api.InitializeProcThreadAttributeList(None, len(values), 0, ctypes.byref(size))
    if not size.value:
        raise ctypes.WinError(ctypes.get_last_error())
    data = ctypes.create_string_buffer(size.value)
    if not _api.InitializeProcThreadAttributeList(data, len(values), 0, ctypes.byref(size)):
        raise ctypes.WinError(ctypes.get_last_error())
    try:
        for key, array in values.items():
            if not _api.UpdateProcThreadAttribute(data, 0, key, array, ctypes.sizeof(array), None, None):
                raise ctypes.WinError(ctypes.get_last_error())
        yield ctypes.addressof(data)
    finally:
        _api.DeleteProcThreadAttributeList(data)


def _compare_names(left, right):
    # Windows ordinal case folding, not Python's expanding Unicode uppercase.
    comparison = _api.CompareStringOrdinal(left, -1, right, -1, True)
    if not comparison:
        raise ctypes.WinError(ctypes.get_last_error())
    return comparison - 2  # CSTR_EQUAL


def _environment(env):
    if env is None:
        return None
    entries = []
    by_name = cmp_to_key(_compare_names)
    for key, value in env.items():
        if not isinstance(key, str) or not isinstance(value, str):
            raise TypeError("environment can only contain strings")
        if "\0" in key or "\0" in value:
            raise ValueError("embedded null character")
        if not key or "=" in key[1:]:  # Windows also permits drive entries like =C:
            raise ValueError("illegal environment variable name")
        entries.append((by_name(key), f"{key}={value}"))
    entries.sort(key=lambda entry: entry[0])
    # For duplicate names (e.g. Path, PATH), the last supplied value wins.
    block = [value for i, (name, value) in enumerate(entries)
             if i + 1 == len(entries) or name != entries[i + 1][0]]
    # The buffer supplies the second trailing NUL, even for an empty mapping.
    return ctypes.create_unicode_buffer("\0".join(block) + "\0")


def _command(args, executable, shell):
    if executable is not None:
        executable = os.fsdecode(executable)
    if isinstance(args, (bytes, os.PathLike)):
        if shell:
            raise TypeError("bytes and path-like args are not allowed with shell=True")
        args = [args]
    if not isinstance(args, str):
        args = subprocess.list2cmdline(args)
    if shell:
        shell_path = executable or os.environ.get("ComSpec")
        if not shell_path:
            shell_path = os.path.join(os.environ.get("SystemRoot", ""), "System32", "cmd.exe")
            if not os.path.isabs(shell_path):
                raise FileNotFoundError("shell not found: neither %ComSpec% nor %SystemRoot% is set")
        if os.path.isabs(shell_path):
            executable = shell_path
        args = f'{shell_path} /c "{args}"'
    return executable, args


class JobProcess(subprocess.Popen):
    """Keep Popen's pipes, readers, timeout and wait handling, replacing only Windows creation.

    CPython's _winapi.CreateProcess exposes only the handle-list attribute, and
    Popen closes the thread we need to resume after the owner's ready callback.
    """

    def __init__(self, args, *, job_handle, **kwargs):
        self._job_handle = job_handle
        super().__init__(args, **kwargs)

    def _execute_child(
        self, args, executable, preexec_fn, close_fds, pass_fds, cwd, env,
        startupinfo, creationflags, shell, p2cread, p2cwrite, c2pread, c2pwrite,
        errread, errwrite, *unused_posix,
    ):
        try:
            if pass_fds:
                raise ValueError("pass_fds not supported on Windows")
            executable, command = _command(args, executable, shell)
            cwd = os.fsdecode(cwd) if cwd is not None else None
            if any("\0" in value for value in (executable, command, cwd) if value is not None):
                raise ValueError("embedded null character")
            info = startupinfo or subprocess.STARTUPINFO()
            startup = _StartupInfoEx(
                cb=ctypes.sizeof(_StartupInfoEx), dwFlags=info.dwFlags,
                wShowWindow=info.wShowWindow, hStdInput=info.hStdInput,
                hStdOutput=info.hStdOutput, hStdError=info.hStdError,
            )
            if shell:
                startup.dwFlags |= subprocess.STARTF_USESHOWWINDOW
                startup.wShowWindow = subprocess.SW_HIDE
            handles = list((info.lpAttributeList or {}).get("handle_list", []))
            stdio = (p2cread, c2pwrite, errwrite)
            if -1 not in stdio:
                startup.dwFlags |= subprocess.STARTF_USESTDHANDLES
                startup.hStdInput, startup.hStdOutput, startup.hStdError = stdio
                if close_fds or handles:
                    handles.extend(stdio)
            handles = self._filter_handle_list(handles)
            if handles and not close_fds:
                warnings.warn("startupinfo.lpAttributeList['handle_list'] overriding close_fds", RuntimeWarning)

            sys.audit("subprocess.Popen", executable, command, cwd, env)
            flags = creationflags | _CREATE_SUSPENDED | _CREATE_UNICODE_ENVIRONMENT | _EXTENDED_STARTUPINFO_PRESENT
            result = _ProcessInfo()
            with _attributes(self._job_handle, handles) as startup.lpAttributeList:
                try:
                    if not _api.CreateProcessW(
                        executable, ctypes.create_unicode_buffer(command), None, None,
                        bool(handles) or not close_fds, flags, _environment(env), cwd,
                        ctypes.byref(startup), ctypes.byref(result),
                    ):
                        raise ctypes.WinError(ctypes.get_last_error())
                    self._handle = subprocess.Handle(result.process)
                    self.primary_thread = subprocess.Handle(result.thread)
                    self.pid = result.pid
                    self._child_created = True
                finally:
                    # A signal can interrupt the return from CreateProcessW before
                    # Popen's Handle objects have taken ownership of the native pair.
                    if result.thread and not hasattr(self, "primary_thread"):
                        subprocess.Handle(result.thread).Close()
                    if result.process and not hasattr(self, "_handle"):
                        subprocess.Handle(result.process).Close()
        finally:
            self._close_pipe_fds(p2cread, p2cwrite, c2pread, c2pwrite, errread, errwrite)

    def resume(self):
        previous = _api.ResumeThread(self.primary_thread)
        if previous == 0xFFFFFFFF:
            raise ctypes.WinError(ctypes.get_last_error())
        if previous != 1:
            raise OSError(f"unexpected primary thread suspend count: {previous}")
