#!/usr/bin/env python3
"""Rewrite a local plugin version to a single Codex cachebuster suffix."""

from __future__ import annotations

import argparse
import json
import re
import secrets
import sys
from datetime import datetime, timezone
from pathlib import Path

from plugin_files import lock_destination, reject_json_constant, write_json_atomically
from validate_plugin import SEMVER_RE


CACHEBUSTER_PREFIX = "codex"


def parse_args() -> argparse.Namespace:
    parser = argparse.ArgumentParser(
        description=(
            "Rewrite a local plugin's version so it preserves everything before '+' and uses "
            "a single +codex.<cachebuster> suffix."
        )
    )
    parser.add_argument("plugin_path", help="Path to the plugin root directory")
    parser.add_argument(
        "--cachebuster",
        help="Optional cachebuster token to embed in the plugin version",
    )
    return parser.parse_args()


def main() -> None:
    args = parse_args()
    plugin_root = Path(args.plugin_path).expanduser().resolve()
    manifest_path = plugin_root / ".codex-plugin" / "plugin.json"
    if not manifest_path.is_file():
        raise FileNotFoundError(f"missing manifest: {manifest_path}")
    with lock_destination(manifest_path):
        manifest = load_manifest(manifest_path)
        version = manifest.get("version")
        if not isinstance(version, str) or not version.strip():
            raise ValueError(f"{manifest_path} must contain a non-empty string 'version'.")
        cachebuster = sanitize_cachebuster(args.cachebuster or default_cachebuster())
        next_version = with_cachebuster(version, cachebuster)
        while args.cachebuster is None and next_version == version:
            next_version = with_cachebuster(version, default_cachebuster())
        if SEMVER_RE.fullmatch(next_version) is None:
            raise ValueError(f"{manifest_path} version prefix must be valid semantic versioning.")
        if next_version == version:
            print(f"Plugin version unchanged: {version}")
            return
        manifest["version"] = next_version
        write_json_atomically(manifest_path, manifest, replace=True)

    print(f"Updated plugin version: {version} -> {next_version}")


def load_manifest(manifest_path: Path) -> dict[str, object]:
    if not manifest_path.is_file():
        raise FileNotFoundError(f"missing manifest: {manifest_path}")
    payload = json.loads(manifest_path.read_text(encoding="utf-8"), parse_constant=reject_json_constant)
    if not isinstance(payload, dict):
        raise ValueError(f"{manifest_path} must contain a JSON object.")
    return payload


def sanitize_cachebuster(value: str) -> str:
    sanitized = re.sub(r"[^a-z0-9-]+", "-", value.strip().lower())
    sanitized = re.sub(r"-{2,}", "-", sanitized).strip("-")
    if not sanitized:
        raise ValueError("Cachebuster must contain at least one letter or digit.")
    return sanitized


def default_cachebuster() -> str:
    timestamp = datetime.now(timezone.utc).strftime("%Y%m%d%H%M%S")
    return f"{timestamp}-{secrets.token_hex(8)}"


def with_cachebuster(version: str, cachebuster: str) -> str:
    version_prefix = version.split("+", 1)[0]
    return f"{version_prefix}+{CACHEBUSTER_PREFIX}.{cachebuster}"


if __name__ == "__main__":
    try:
        main()
    except Exception as err:  # noqa: BLE001 - CLI should surface a single clear message.
        print(str(err), file=sys.stderr)
        raise SystemExit(1) from err
