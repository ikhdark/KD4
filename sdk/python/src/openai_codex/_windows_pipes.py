"""Windows named-pipe I/O owned by the original SDK subprocess generation."""

from __future__ import annotations

import _overlapped
import _winapi
import ctypes
import subprocess
import threading
from asyncio.windows_utils import Popen as Popen  # re-exported for client.py
from ctypes import wintypes
from typing import BinaryIO, Iterator

from .errors import TransportClosedError

_KERNEL32 = ctypes.WinDLL("kernel32", use_last_error=True)
_SET_EVENT = _KERNEL32.SetEvent
_SET_EVENT.argtypes = (wintypes.HANDLE,)
_SET_EVENT.restype = wintypes.BOOL
_EOF_ERRORS = frozenset({109, 232, 233})  # broken, closing, disconnected pipe
_STOPPED = 0
_IO_READY = 1
_ROOT_EXITED = 2


class NativeStopEvent(threading.Event):
    """A stop request wakes both Python waits and overlapped pipe waits."""

    def __init__(self) -> None:
        super().__init__()
        self.handle = _overlapped.CreateEvent(None, True, False, None)

    def set(self) -> None:
        super().set()
        if not _SET_EVENT(self.handle):
            raise ctypes.WinError(ctypes.get_last_error())

    def __del__(self, close_handle=_winapi.CloseHandle) -> None:
        handle = getattr(self, "handle", None)
        if handle is not None:
            try:
                close_handle(handle)
            except OSError:
                pass


def _finish(
    ov, status: int, stopped: NativeStopEvent, root_handle: int | None,
) -> tuple[int, int, int]:
    if status != _winapi.ERROR_IO_PENDING:
        return _IO_READY, *ov.GetOverlappedResult(True)
    # Default to cancellation if the native wait itself raises.
    observed = _STOPPED
    handles = (stopped.handle, ov.event)
    if root_handle is not None:
        handles += (root_handle,)
    try:
        # A signaled stop wins over successful I/O. If the parent exits
        # concurrently with I/O, account for the completed bytes first.
        observed = _winapi.WaitForMultipleObjects(handles, False, _winapi.INFINITE)
        if observed not in (_STOPPED, _IO_READY, _ROOT_EXITED):
            raise OSError(f"unexpected Windows pipe wait result: {observed}")
    finally:
        try:
            if observed != _IO_READY or stopped.is_set():
                ov.cancel()
        finally:
            # This is the owner, not the shutdown thread. Settle cancellation
            # before releasing buffers, the OVERLAPPED object or its event.
            count, error = ov.GetOverlappedResult(True)
    return observed, count, error


def _read(
    handle: int, size: int, stopped: NativeStopEvent, root_handle: int | None,
) -> bytes | None:
    try:
        ov, pending = _winapi.ReadFile(handle, size, overlapped=True)
        observed, _, error = _finish(ov, pending, stopped, root_handle)
    except OSError as error:
        if error.winerror in _EOF_ERRORS:
            return b""
        raise
    if stopped.is_set():
        return None
    if error == 0:
        return ov.getbuffer()
    if error in _EOF_ERRORS:
        return b""
    if error == _winapi.ERROR_OPERATION_ABORTED and observed == _ROOT_EXITED:
        return None  # The original process died; the caller owns a bounded drain.
    raise ctypes.WinError(error)


def read_chunks(
    pipe: BinaryIO, proc: subprocess.Popen[bytes], stopped: NativeStopEvent, read_size: int,
) -> Iterator[bytes]:
    # asyncio.windows_utils.Popen gives the owner an overlapped Win32 HANDLE,
    # rather than a CRT fd. The child's inherited ends remain blocking stdio.
    handle = pipe.fileno()
    while not stopped.is_set():
        if proc.poll() is not None:
            try:
                # Byte-mode pipes have no current-message remainder.
                remaining, _ = _winapi.PeekNamedPipe(handle)
            except OSError as error:
                if error.winerror in _EOF_ERRORS:
                    yield b""
                    return
                raise
            # Fix the drain extent at root exit. A descendant that inherits or
            # continually writes the endpoint cannot extend it or keep it open.
            while remaining and not stopped.is_set():
                chunk = _read(handle, min(remaining, read_size), stopped, None)
                if chunk is None:
                    return
                yield chunk
                if not chunk:
                    return
                remaining -= len(chunk)
            if not stopped.is_set():
                try:
                    _winapi.PeekNamedPipe(handle)
                except OSError as error:
                    if error.winerror in _EOF_ERRORS:
                        yield b""
                        return
                    raise
            return
        chunk = _read(handle, read_size, stopped, int(proc._handle))
        if chunk is not None:
            yield chunk
            if not chunk:
                return


def write_frame(
    pipe: BinaryIO, proc: subprocess.Popen[bytes], stopped: NativeStopEvent, frame: bytes,
) -> None:
    view = memoryview(frame)
    while view:
        if stopped.is_set() or proc.poll() is not None:
            raise TransportClosedError("Codex process closed during write")
        ov, pending = _winapi.WriteFile(pipe.fileno(), view[:65536], overlapped=True)
        observed, count, error = _finish(ov, pending, stopped, int(proc._handle))
        if observed != _IO_READY or stopped.is_set():
            raise TransportClosedError("Codex process closed during write")
        if error or count == 0:
            raise ctypes.WinError(error or 109)
        view = view[count:]
