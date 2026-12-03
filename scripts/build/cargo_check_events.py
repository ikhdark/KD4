"""Collect coarse Windows control-directory notifications, not stability proof."""

import ctypes
from ctypes import wintypes
import os
import re


_MAX_PATHS = 128
_MAX_DIRECTORIES = 128
_MAX_PATH_LENGTH = 1024
_MAX_REASONS = 16
_DRIVE_FIXED = 3
_DIRECTORY = 0x10
_REPARSE_POINT = 0x400
_INVALID_ATTRIBUTES = 0xFFFFFFFF
_INVALID_HANDLE = ctypes.c_void_p(-1).value
_FILE_NOT_FOUND = 2
_WAIT_OBJECT_0 = 0
_WAIT_TIMEOUT = 258
_WAIT_FAILED = 0xFFFFFFFF
# File and directory names, attributes, size, last write, creation, and
# security. Omit last-access time: taking the snapshots can update it.
_WATCH_FILTER = 0x01 | 0x02 | 0x04 | 0x08 | 0x10 | 0x40 | 0x100
_FIXED_VOLUME_TARGET = re.compile(r"\\Device\\HarddiskVolume[0-9]+", re.IGNORECASE)
_UNSAFE_COMPONENT = re.compile(r'[<>:"|?*\x00-\x1f]|[ .]$')
_DOS_DEVICE = re.compile(
    r"(?:CON|PRN|AUX|NUL|CONIN\$|CONOUT\$|(?:COM|LPT)[1-9¹²³]) *$",
    re.IGNORECASE,
)


def _kernel32():
    api = ctypes.WinDLL("kernel32", use_last_error=True)
    signatures = (
        ("GetDriveTypeW", wintypes.UINT, (wintypes.LPCWSTR,)),
        ("QueryDosDeviceW", wintypes.DWORD,
         (wintypes.LPCWSTR, wintypes.LPWSTR, wintypes.DWORD)),
        ("GetFileAttributesW", wintypes.DWORD, (wintypes.LPCWSTR,)),
        ("FindFirstChangeNotificationW", wintypes.HANDLE,
         (wintypes.LPCWSTR, wintypes.BOOL, wintypes.DWORD)),
        ("WaitForSingleObject", wintypes.DWORD, (wintypes.HANDLE, wintypes.DWORD)),
        ("FindCloseChangeNotification", wintypes.BOOL, (wintypes.HANDLE,)),
    )
    for name, result, args in signatures:
        function = getattr(api, name)
        function.restype = result
        function.argtypes = args
    return api


def _lexical_prefixes(path):
    if len(path) > _MAX_PATH_LENGTH:
        return None
    if not re.match(r"^[a-zA-Z]:[\\/]", path):
        return None
    # Preserve spelling and separators, and do not resolve away any namespace
    # component. Refuse spellings that Win32 might reinterpret or normalize.
    prefixes = [path[:3]]
    end = 3
    for name in re.split(r"[\\/]", path[3:]):
        if (
            not name
            or _UNSAFE_COMPONENT.search(name)
            or _DOS_DEVICE.fullmatch(name.partition(".")[0])
        ):
            return None
        end += len(name)
        prefixes.append(path[:end])
        end += 1  # The original separator.
    return prefixes


class ControlPathWatch:
    """Single-use observer for the interval bracketed by start() and finish().

    Each non-recursive directory registration gives one sticky signal, with no
    per-event buffer, async user I/O, threads, or rearm gap. The API identifies
    neither the changed entry nor dropped/delayed events. Windows may defer
    write/size notifications until cache flush; quiet is not a guarantee that
    no transient changes occurred.
    """

    def __init__(self, paths):
        self._paths = paths
        self._api = None
        self._handles = {}
        self._drives = {}
        self._reasons = []
        self._omitted_reasons = 0
        self._started = False
        self._closed = False
        self._summary = None

    def _reason(self, reason, path=None, *, error=None):
        if len(self._reasons) == _MAX_REASONS:
            self._omitted_reasons += 1
            return
        issue = {"reason": reason}
        if path is not None:
            issue["path"] = path[:_MAX_PATH_LENGTH]
        if error is not None:
            issue["win32Error"] = error
        self._reasons.append(issue)

    def _drive_target(self, drive):
        mapping = ctypes.create_unicode_buffer(1024)
        if not self._api.QueryDosDeviceW(drive, mapping, len(mapping)):
            self._reason("drive_mapping_unavailable", drive, error=ctypes.get_last_error())
            return None
        # The first string is the current mapping; other strings are stale.
        return mapping.value

    def _local_drive(self, root):
        # Drive letters are insensitive even if a child directory is not.
        drive = root[:2].upper()
        if drive not in self._drives:
            target = self._drive_target(drive)
            if target is not None:
                if not _FIXED_VOLUME_TARGET.fullmatch(target):
                    self._reason("unsupported_drive_mapping", root)
                    target = None
                elif self._api.GetDriveTypeW(drive + "\\") != _DRIVE_FIXED:
                    self._reason("non_fixed_or_unavailable_drive", root)
                    target = None
            self._drives[drive] = target
        return self._drives[drive] is not None

    def _check_drive_mappings(self):
        # Local object namespace lookup, not disk or network I/O. It detects
        # remapping still visible at a sampling point, not transient remaps.
        for drive, target in self._drives.items():
            if target is None:
                continue
            try:
                current = self._drive_target(drive)
            except OSError as error:
                self._reason("drive_mapping_unavailable", drive,
                             error=getattr(error, "winerror", None))
            else:
                if current is not None and current != target:
                    self._reason("drive_mapping_changed", drive)

    def _arm_path(self, path):
        prefixes = _lexical_prefixes(path)
        if prefixes is None:
            self._reason("unsupported_lexical_path", path)
            return
        if not self._local_drive(prefixes[0]):
            return
        for i, prefix in enumerate(prefixes):
            is_leaf = i == len(prefixes) - 1
            if not is_leaf and prefix in self._handles:
                continue
            attributes = self._api.GetFileAttributesW(prefix)
            if attributes == _INVALID_ATTRIBUTES:
                error = ctypes.get_last_error()
                # A missing child can only appear via its already-armed
                # parent, even when several trailing components are missing.
                if i == 0 or error != _FILE_NOT_FOUND:
                    self._reason("path_attributes_unavailable", prefix, error=error)
                return
            if attributes & _REPARSE_POINT:
                self._reason("reparse_point", prefix)
                return
            is_directory = bool(attributes & _DIRECTORY)
            if is_leaf:
                if is_directory:
                    self._reason("control_path_is_directory", prefix)
                return
            if not is_directory:
                self._reason("non_directory_ancestor", prefix)
                return
            if len(self._handles) == _MAX_DIRECTORIES:
                self._reason("watch_directory_limit", prefix)
                return
            # Arm top-down so that a replacement of this directory while
            # adding its handle can already signal its lexical parent.
            handle = self._api.FindFirstChangeNotificationW(prefix, False, _WATCH_FILTER)
            if handle in (None, 0, _INVALID_HANDLE):
                self._reason("registration_failed", prefix, error=ctypes.get_last_error())
                return
            self._handles[prefix] = handle

    def start(self):
        """Arm before the first snapshot, without treating a gap as quiet."""
        if self._started or self._closed:
            return
        self._started = True
        if os.name != "nt":
            self._reason("windows_notifications_unavailable")
            return
        if not 0 < len(self._paths) <= _MAX_PATHS:
            self._reason("invalid_watch_path_count")
            return
        try:
            self._api = _kernel32()
            for path in self._paths:
                self._arm_path(path)
            self._check_drive_mappings()
        except (OSError, AttributeError) as error:
            self._reason("native_registration_unavailable", error=getattr(error, "winerror", None))
        except BaseException:
            self.close()
            raise

    def finish(self):
        """Sample the latched signals after the second snapshot, then close."""
        if self._summary is not None:
            return self._summary
        watched = list(self._handles)
        signaled = []
        try:
            if not self._started or self._closed:
                self._reason("observer_not_active")
            else:
                self._check_drive_mappings()
            for path, handle in self._handles.items():
                try:
                    result = self._api.WaitForSingleObject(handle, 0)
                except OSError as error:
                    self._reason("wait_failed", path, error=getattr(error, "winerror", None))
                    continue
                if result == _WAIT_OBJECT_0:
                    signaled.append(path)
                elif result == _WAIT_FAILED:
                    self._reason("wait_failed", path, error=ctypes.get_last_error())
                elif result != _WAIT_TIMEOUT:
                    self._reason("unexpected_wait_status", path)
        finally:
            self.close()

        if os.name != "nt":
            status = "unsupported"
        elif self._reasons or not watched:
            status = "unknown"
        else:
            status = "changed" if signaled else "no_notifications_observed"
        self._summary = {
            "status": status,
            "watchedDirectories": watched,
            "signaledDirectories": signaled,
            "reasons": self._reasons,
            "omittedReasonCount": self._omitted_reasons,
        }
        return self._summary

    def close(self):
        """Close every owned registration once, including partial setup."""
        if self._closed:
            return
        self._closed = True
        handles, self._handles = self._handles, {}
        for path, handle in handles.items():
            try:
                if not self._api.FindCloseChangeNotification(handle):
                    self._reason("close_failed", path, error=ctypes.get_last_error())
            except OSError as error:
                self._reason("close_failed", path, error=getattr(error, "winerror", None))
