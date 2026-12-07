"""Resolve the explicit or locally built ripgrep executable for packaging."""

import tomllib
from contextlib import ExitStack
from pathlib import Path

from scripts.build.package_cargo import build_ripgrep
from scripts.build.package_cargo import ripgrep_package_target

from .targets import REPO_ROOT
from .targets import TargetSpec
from .targets import resolve_input_path


RIPGREP_VERSION = "16.0.0"
RIPGREP_MANIFEST = REPO_ROOT / "third_party" / "ripgrep" / "Cargo.toml"


def resolve_rg_bin(
    spec: TargetSpec,
    rg_bin: Path | None,
    *,
    cargo: str = "cargo",
    build_outputs: ExitStack | None = None,
) -> Path:
    if rg_bin is not None:
        return resolve_input_path(
            rg_bin,
            "ripgrep executable",
            "--rg-bin",
            canonicalize=False,
        )

    if build_outputs is None:
        raise RuntimeError("The bundled ripgrep build requires a package output scope")
    for path in (RIPGREP_MANIFEST, RIPGREP_MANIFEST.with_name("Cargo.lock")):
        if not path.is_file():
            raise RuntimeError(f"Required bundled ripgrep source is missing: {path}")
    with RIPGREP_MANIFEST.open("rb") as handle:
        version = tomllib.load(handle).get("package", {}).get("version")
    if version != RIPGREP_VERSION:
        raise RuntimeError(f"Expected bundled ripgrep {RIPGREP_VERSION}, found {version}")

    return build_ripgrep(
        spec,
        cargo=cargo,
        manifest=RIPGREP_MANIFEST,
        target_dir=build_outputs.enter_context(ripgrep_package_target(spec)),
    )
