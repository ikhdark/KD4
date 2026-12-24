"""Version discovery for Codex packages."""

import re
from functools import cache
from pathlib import Path

try:
    import tomllib
except ModuleNotFoundError:  # Python 3.10 checkout SDK
    import tomli as tomllib

from .targets import REPO_ROOT

SEMANTIC_VERSION = re.compile(
    r"(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)"
    r"(?:-(?:0|[1-9][0-9]*|[0-9]*[A-Za-z-][0-9A-Za-z-]*)"
    r"(?:\.(?:0|[1-9][0-9]*|[0-9]*[A-Za-z-][0-9A-Za-z-]*))*)?"
    r"(?:\+[0-9A-Za-z-]+(?:\.[0-9A-Za-z-]+)*)?"
)


def parse_entrypoint_version(stdout: str) -> str | None:
    """Read the first nonblank version record, not trailing build metadata."""
    record = next((line.split() for line in stdout.splitlines() if line.strip()), [])
    if len(record) == 2 and record[0] in {"codex", "codex-cli", "codex-app-server"}:
        record = record[1:]
    if len(record) == 1 and SEMANTIC_VERSION.fullmatch(record[0]):
        return record[0]
    return None


@cache
def read_workspace_version(cargo_toml: Path | None = None) -> str:
    cargo_toml = cargo_toml or REPO_ROOT / "codex-rs" / "Cargo.toml"
    data = tomllib.loads(cargo_toml.read_text(encoding="utf-8"))
    version = data.get("workspace", {}).get("package", {}).get("version")
    if isinstance(version, str) and version.strip():
        return version

    raise RuntimeError(f"Could not find [workspace.package].version in {cargo_toml}")
