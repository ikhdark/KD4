from __future__ import annotations

import json
import os
from pathlib import Path

from hatchling.builders.hooks.plugin.interface import BuildHookInterface
from packaging.version import Version

WINDOWS_TARGETS = {
    "win_amd64": "x86_64-pc-windows-msvc",
    "win_arm64": "aarch64-pc-windows-msvc",
}


def _platform_tag() -> str:
    from packaging.tags import sys_tags

    return next(iter(sys_tags())).platform


class RuntimeBuildHook(BuildHookInterface):
    def initialize(self, version: str, build_data: dict[str, object]) -> None:
        del version
        if self.target_name == "sdist":
            raise RuntimeError(
                "openai-codex-cli-bin is wheel-only; source distributions are not supported."
            )

        platform_tag = self.config.get("platform-tag") or os.environ.get(
            "CODEX_CLI_BIN_PLATFORM_TAG"
        )
        if not isinstance(platform_tag, str) or not platform_tag:
            platform_tag = _platform_tag()
        if platform_tag not in WINDOWS_TARGETS:
            raise RuntimeError(
                "openai-codex-cli-bin is Windows-only; "
                f"unsupported wheel platform tag: {platform_tag}"
            )

        self._require_runtime_payload(WINDOWS_TARGETS[platform_tag])

        build_data["pure_python"] = False
        build_data["infer_tag"] = False
        build_data["tag"] = f"py3-none-{platform_tag}"

    def _require_runtime_payload(self, target: str) -> None:
        root = Path(self.root) / "src" / "codex_cli_bin"
        for path in ("codex-package.json", "bin/codex.exe"):
            if not (root / path).is_file():
                raise RuntimeError(
                    f"Missing runtime file {path}; run stage-runtime before building a wheel."
                )
        for path in ("codex-resources", "codex-path"):
            if not (root / path).is_dir():
                raise RuntimeError(
                    f"Missing runtime directory {path}; run stage-runtime before building a wheel."
                )

        metadata = json.loads((root / "codex-package.json").read_text(encoding="utf-8"))
        if not isinstance(metadata, dict):
            raise RuntimeError("Expected an object in codex-package.json.")
        layout_version = metadata.get("layoutVersion")
        if type(layout_version) is not int or layout_version != 4:
            raise RuntimeError("Unsupported runtime package layout; run stage-runtime again.")
        archive_target = metadata.get("target")
        if archive_target != target:
            raise RuntimeError(
                f"Runtime archive target {archive_target!r} does not match wheel target {target!r}."
            )

        archive_version = metadata.get("version")
        wheel_version = self.metadata.version
        if not isinstance(archive_version, str) or Version(
            archive_version.strip().removeprefix("rust-")
        ) != Version(wheel_version):
            raise RuntimeError(
                f"Runtime archive version {archive_version!r} "
                f"does not match wheel version {wheel_version!r}."
            )
