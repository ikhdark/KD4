"""Package KD4-owned managed Cargo sources inside a portable KDR sdist."""

import os
from pathlib import Path
from shutil import copyfile

from setuptools.command.sdist import sdist


_OWNER = Path(__file__).resolve().parent / "kdr_legacy"
# KD4's scripts/build keeps these in one version; the sdist bundles them with the package.
# rust_tool_env.py reads the shared Cargo settings from the directory it is in.
_SINGLE_VERSION = (
    "cargo_resources.py", "rust_tool_env.py", "common-rust-env.ps1", "cargo_lane_patterns.json",
    "cargo-config.toml",
)
_PACKAGE = Path("backend/kdr_build_shared")
_MAPPING = 'kdr_build_shared = "../KD4/scripts/build/kdr_legacy"'
_HOOK = '[tool.setuptools.cmdclass]\nsdist = "kdr.SharedBuildSdist"\n\n'


class SharedBuildSdist(sdist):
    def make_release_tree(self, base_dir, files):
        local = []
        shared = {}
        for filename in files:
            path = Path(filename)
            if path.is_absolute() or ".." in path.parts:
                source = Path(os.path.abspath(path))
                if not source.is_relative_to(_OWNER):
                    raise ValueError(f"source distribution contains an unexpected external path: {path}")
                relative = source.relative_to(_OWNER)
                for part in (source, *source.parents):
                    if part.is_symlink() or part.is_junction():
                        raise ValueError(f"source distribution input is redirected: {part}")
                if not source.is_file():
                    raise ValueError(f"source distribution input is not a file: {source}")
                shared[relative] = source
            elif path not in {Path("pyproject.toml"), Path("kdr.egg-info/SOURCES.txt")}:
                local.append(filename)
        for name in _SINGLE_VERSION:
            source = _OWNER.parent / name
            for part in (source, *source.parents):
                if part.is_symlink() or part.is_junction():
                    raise ValueError(f"source distribution input is redirected: {part}")
            if not source.is_file():
                raise ValueError(f"source distribution input is not a file: {source}")
            shared[Path(name)] = source
        if not all(path in shared for path in map(Path, (
            "__init__.py", "managed_cargo/__init__.py", "cargo_lane_patterns.json",
        ))):
            raise ValueError("source distribution is missing the KD4 managed Cargo package")
        config = Path("pyproject.toml").read_text(encoding="utf-8")
        if config.count(_MAPPING) != 1 or config.count(_HOOK) != 1:
            raise ValueError("source distribution package mapping changed")
        super().make_release_tree(base_dir, local)
        destination = Path(base_dir)
        for relative, source in shared.items():
            target = destination / _PACKAGE / relative
            target.parent.mkdir(parents=True, exist_ok=True)
            if target.exists(follow_symlinks=False):
                raise FileExistsError(target)
            copyfile(source, target)
        # Do not rewrite a staged hardlink to the checkout's pyproject.toml.
        with (destination / "pyproject.toml").open("x", encoding="utf-8", newline="\n") as output:
            output.write(config.replace(_MAPPING, f'kdr_build_shared = "{_PACKAGE.as_posix()}"').replace(_HOOK, ""))
