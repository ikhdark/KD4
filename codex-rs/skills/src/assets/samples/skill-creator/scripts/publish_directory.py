"""Publish a completed skill directory without replacing a competing destination."""

import ctypes
import errno
import os
import sys


def publish_directory(source, destination):
    # Windows rename never overwrites a destination. A plain POSIX rename can
    # overwrite an empty directory, so use the OS's exclusive rename operation.
    if os.name == "nt":
        os.rename(source, destination)
        return

    libc = ctypes.CDLL(None, use_errno=True)
    src = os.fsencode(source)
    dst = os.fsencode(destination)
    if sys.platform == "darwin" and hasattr(libc, "renamex_np"):
        rename = libc.renamex_np
        rename.argtypes = (ctypes.c_char_p, ctypes.c_char_p, ctypes.c_uint)
        rename.restype = ctypes.c_int
        result = rename(src, dst, 4)  # RENAME_EXCL
    else:
        raise OSError(errno.ENOTSUP, "Exclusive directory rename is unavailable", destination)
    if result != 0:
        code = ctypes.get_errno()
        raise OSError(code, os.strerror(code), destination)
