"""Capture and compare source-bound Cargo timing settings."""

from __future__ import annotations

import hashlib
import json
from pathlib import Path
import tomllib
from typing import Mapping


def _physical_memory_gib() -> int | None:
    """Installed RAM, whole GiB so firmware reservations cannot split one host."""
    try:
        import ctypes

        kilobytes = ctypes.c_ulonglong()
        if not ctypes.windll.kernel32.GetPhysicallyInstalledSystemMemory(ctypes.byref(kilobytes)):
            return None
        return round(kilobytes.value / 2**20)
    except (AttributeError, OSError, ValueError):
        return None


def _timing_profile_inputs(repo_root: Path, context: Mapping[str, object], env: Mapping[str, str]) -> dict | None:
    """Capture manifests that can select or declare a Cargo workspace profile."""
    selected = context.get("selectedManifest")
    if not isinstance(selected, str):
        return None
    try:
        root = repo_root.resolve()
        manifest = (root / selected).resolve(strict=True)
        manifests = [manifest]
        data = manifest.read_bytes()
        package = tomllib.loads(data.decode("utf-8")).get("package", {})
        if isinstance(package, dict) and isinstance(package.get("workspace"), str):
            manifests.append((manifest.parent / package["workspace"] / "Cargo.toml").resolve(strict=True))
        manifests.extend(parent / "Cargo.toml" for parent in manifest.parent.parents
                         if (parent / "Cargo.toml").is_file())
        return {
            "manifests": {
                path.relative_to(root).as_posix() if path.is_relative_to(root) else str(path):
                hashlib.sha256(data if path == manifest else path.read_bytes()).hexdigest()
                for path in dict.fromkeys(manifests)
            },
            "buildIncremental": env.get("CARGO_BUILD_INCREMENTAL"),
        }
    except (OSError, ValueError):
        return None


def build_timing_profile(path: Path) -> dict[str, object]:
    """Comparable managed compilation settings, deliberately excluding source content."""
    raw = path.read_bytes()
    receipt = json.loads(raw)
    evidence = receipt.get("timingEvidence") or {}
    context = evidence.get("buildContext") or {}
    command = receipt.get("command")
    required = ("version", "workingDirectory", "selectedManifest", "options",
                "packages", "environment", "tools", "configs")
    if (receipt.get("status") != "complete" or receipt.get("cargoExitCode") != 0
            or type(receipt.get("cargoMs")) not in (int, float) or evidence.get("sourceUnchanged") is not True
            or evidence.get("schemaVersion") != 1 or not isinstance(command, list)
            or not command or Path(command[0]).stem.lower() != "cargo"
            or not evidence.get("rustc") or not evidence.get("sourceManifest", {}).get("sha256")
            or not evidence.get("profileInputs") or evidence.get("profileInputsUnchanged") is not True
            or any(key not in context for key in required) or not context.get("selectedManifest")
            or context.get("reuseGaps") != []):
        raise ValueError(f"missing complete managed Cargo build settings: {path}")
    return {
        "receipt": str(path.resolve()), "receiptSha256": hashlib.sha256(raw).hexdigest(),
        "sourceManifest": evidence["sourceManifest"]["sha256"],
        "settings": {**{key: context[key] for key in required}, "command": command,
                     "compileTimeEnvironment": context.get("compileTimeEnvironment", {}),
                     "profileInputs": evidence["profileInputs"], "rustc": evidence["rustc"]},
    }
