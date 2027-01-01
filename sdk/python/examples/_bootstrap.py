from __future__ import annotations

import argparse
import base64
import contextlib
import importlib.util
import sys
import tempfile
import zlib
from functools import cache
from pathlib import Path
from typing import Any, Iterator

_SDK_PYTHON_DIR = Path(__file__).resolve().parents[1]
_SDK_PYTHON_STR = str(_SDK_PYTHON_DIR)
if _SDK_PYTHON_STR not in sys.path:
    sys.path.insert(0, _SDK_PYTHON_STR)


@cache
def _example_args() -> argparse.Namespace:
    parser = argparse.ArgumentParser(
        allow_abbrev=False,
        description="Run this example against the checkout's SDK source.",
        epilog=(
            "Running the example may authenticate or make live model requests. "
            "Without --codex-bin, the bootstrap may download and install the pinned "
            "release runtime in this Python environment."
        ),
    )
    parser.add_argument(
        "--codex-bin",
        type=Path,
        help="Use an existing local KD4 executable instead of the pinned release package.",
    )
    args = parser.parse_args()
    if args.codex_bin is not None:
        args.codex_bin = args.codex_bin.expanduser().resolve()
        if not args.codex_bin.is_file():
            parser.error(f"Codex executable not found: {args.codex_bin}")
    return args


def _ensure_runtime_dependencies(sdk_python_dir: Path) -> None:
    if importlib.util.find_spec("pydantic") is not None:
        return

    python = sys.executable
    project = str(sdk_python_dir).replace("'", "''")
    raise RuntimeError(
        "Missing required dependency: pydantic.\n"
        f"Interpreter: {python}\n"
        "To use the project environment in PowerShell:\n"
        f"  Set-Location -LiteralPath '{project}' -ErrorAction Stop\n"
        "  uv sync --group dev --frozen --no-install-package openai-codex-cli-bin\n"
        "Run the example with the project's .venv interpreter, or install dependencies "
        "separately for the interpreter above."
    )


def ensure_local_sdk_src() -> Path:
    """Add sdk/python/src to sys.path so examples run without installing the package."""
    _example_args()  # Help and argument errors must exit before dependency checks.
    sdk_python_dir = _SDK_PYTHON_DIR
    src_dir = sdk_python_dir / "src"
    package_dir = src_dir / "openai_codex"
    if not package_dir.exists():
        raise RuntimeError(f"Could not locate local SDK package at {package_dir}")

    _ensure_runtime_dependencies(sdk_python_dir)

    src_str = str(src_dir)
    if src_str not in sys.path:
        sys.path.insert(0, src_str)
    return src_dir


def runtime_config():
    """Return an example-friendly CodexConfig for repo-source SDK usage."""
    from openai_codex import CodexConfig

    args = _example_args()
    if args.codex_bin is not None:
        return CodexConfig(codex_bin=str(args.codex_bin))

    from _runtime_setup import ensure_runtime_package_installed

    ensure_runtime_package_installed(sys.executable, _SDK_PYTHON_DIR)
    return CodexConfig()


def _png_chunk(chunk_type: bytes, data: bytes) -> bytes:
    import struct

    payload = chunk_type + data
    checksum = zlib.crc32(payload) & 0xFFFFFFFF
    return struct.pack(">I", len(data)) + payload + struct.pack(">I", checksum)


def _generated_sample_png_bytes() -> bytes:
    import struct

    width = 96
    height = 96
    top_left = (120, 180, 255)
    top_right = (255, 220, 90)
    bottom_left = (90, 180, 95)
    bottom_right = (180, 85, 85)

    rows = bytearray()
    for y in range(height):
        rows.append(0)
        for x in range(width):
            if y < height // 2 and x < width // 2:
                color = top_left
            elif y < height // 2:
                color = top_right
            elif x < width // 2:
                color = bottom_left
            else:
                color = bottom_right
            rows.extend(color)

    header = struct.pack(">IIBBBBB", width, height, 8, 2, 0, 0, 0)
    return (
        b"\x89PNG\r\n\x1a\n"
        + _png_chunk(b"IHDR", header)
        + _png_chunk(b"IDAT", zlib.compress(bytes(rows)))
        + _png_chunk(b"IEND", b"")
    )


def generated_sample_image_data_url() -> str:
    encoded = base64.b64encode(_generated_sample_png_bytes()).decode("ascii")
    return f"data:image/png;base64,{encoded}"


@contextlib.contextmanager
def temporary_sample_image_path() -> Iterator[Path]:
    with tempfile.TemporaryDirectory(prefix="codex-python-example-image-") as temp_root:
        image_path = Path(temp_root) / "generated_sample.png"
        image_path.write_bytes(_generated_sample_png_bytes())
        yield image_path


def server_label(metadata: Any) -> str:
    return f"{metadata.serverInfo.name} {metadata.serverInfo.version}"
