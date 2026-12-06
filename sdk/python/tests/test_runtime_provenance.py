from __future__ import annotations

import importlib.util
import json
import subprocess
import sys
import tarfile
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

from openai_codex import _runtime_integrity as integrity, client

SDK = Path(__file__).resolve().parents[1]


def load_script(name, path):
    spec = importlib.util.spec_from_file_location(name, path)
    assert spec is not None and spec.loader is not None
    module = importlib.util.module_from_spec(spec)
    sys.modules[name] = module
    spec.loader.exec_module(module)
    return module


class RuntimeProvenanceTests(unittest.TestCase):
    version = "0.166.0"
    platform = "win_amd64"

    def make_runtime(self, root, content):
        pkg = root / "codex_cli_bin"
        (pkg / "bin").mkdir(parents=True)
        (pkg / "bin/codex.exe").write_bytes(content)
        (pkg / "codex-package.json").write_text(
            json.dumps({"version": self.version}), encoding="utf-8",
        )
        # Probe and pin verification must not import unverified package code.
        (pkg / "__init__.py").write_text("raise AssertionError('unverified import')\n")
        dist = root / f"openai_codex_cli_bin-{self.version}.dist-info"
        dist.mkdir()
        (dist / "METADATA").write_text(
            f"Name: openai-codex-cli-bin\nVersion: {self.version}\n", encoding="utf-8",
        )
        return pkg

    def test_bootstrap_and_client_verify_same_version_before_reuse(self):
        runtime = load_script("sdk_runtime_setup", SDK / "_runtime_setup.py")
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            environments = {}
            for name in ("approved", "other"):
                env = root / name
                subprocess.run(
                    [sys.executable, "-B", "-m", "venv", "--without-pip", str(env)], check=True,
                )
                package = self.make_runtime(env / "Lib/site-packages", name.encode())
                environments[package] = env / "Scripts/python.exe"
            approved = next(iter(environments))
            pin = root / integrity.PIN_FILENAME
            expected = integrity.runtime_inventory(approved)
            pin.write_text(json.dumps({
                "format": 1, "runtimeVersion": self.version, "platforms": {self.platform: expected},
            }), encoding="utf-8")
            for pkg, interpreter in environments.items():
                with (
                    self.subTest(root=pkg.parent),
                    patch.object(sys, "path", [str(pkg.parent), *sys.path]),
                    patch.object(runtime, "_runtime_pin_path", return_value=pin),
                    patch.object(runtime, "platform_wheel_tag", return_value=self.platform),
                    patch.object(runtime, "pinned_runtime_version", return_value=self.version),
                    patch.object(runtime, "_download_release_archive") as download,
                    patch.object(client, "_packaged_runtime_pin", return_value=expected),
                ):
                    if pkg == approved:
                        self.assertEqual(runtime.ensure_runtime_package_installed(interpreter, SDK),
                                         self.version)
                        self.assertEqual(client._installed_codex_path(), pkg / "bin/codex.exe")
                    else:
                        with self.assertRaisesRegex(runtime.RuntimeSetupError, "pinned KD4 release"):
                            runtime.ensure_runtime_package_installed(interpreter, SDK)
                        with self.assertRaisesRegex(ValueError, "pinned KD4 release"):
                            client._installed_codex_path()
                    download.assert_not_called()

    def test_legacy_bootstrap_checks_downloaded_payload(self):
        runtime = load_script("sdk_runtime_legacy_setup", SDK / "_runtime_setup.py")
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            staged = root / "stage"
            self.make_runtime(staged / "src", b"official")
            installed = self.make_runtime(root / "installed", b"different")
            with (
                patch.object(runtime, "_runtime_pin_path", return_value=root / "missing.json"),
                patch.object(runtime, "platform_wheel_tag", return_value=self.platform),
                patch.object(runtime, "pinned_runtime_version", return_value=self.version),
                patch.object(runtime, "_installed_runtime", return_value=(self.version, installed / "__init__.py")),
                patch.object(runtime, "_download_release_archive", return_value=root / "official.tar.gz") as download,
                patch.object(runtime, "_stage_runtime_package", return_value=staged),
                patch.object(runtime, "_install_runtime_package") as install,
                patch.object(runtime, "_require_current_runtime_origin"),
            ):
                with self.assertRaisesRegex(runtime.RuntimeSetupError, "pinned KD4 release"):
                    runtime.ensure_runtime_package_installed(sys.executable, SDK)
                (installed / "bin/codex.exe").write_bytes(b"official")
                self.assertEqual(runtime.ensure_runtime_package_installed(sys.executable, SDK), self.version)
                self.assertEqual(download.call_count, 2)
                install.assert_not_called()

    def test_sdk_stage_writes_platform_pins_from_the_matching_archives(self):
        update = load_script("sdk_runtime_stage", SDK / "scripts/update_sdk_artifacts.py")
        with patch.object(sys, "path", [str(SDK.parents[1]), *sys.path]):
            from scripts.codex_package import layout
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            archives = {}
            release_inventory = {}
            for tag in integrity.PLATFORMS:
                payload = self.make_runtime(root / tag, tag.encode())
                archive = root / (tag + ".tar.gz")
                with tarfile.open(archive, "w:gz") as tar:
                    for entry in ("bin", "codex-package.json"):
                        tar.add(payload / entry, arcname=entry)
                archives[tag] = archive
                release_inventory[tag] = integrity.runtime_inventory(payload)
            # This fixture only substitutes the native PE/version check; SDK
            # staging, archive extraction, version matching, and hashing are real.
            with patch.object(layout, "validate_package_dir", wraps=lambda *args: None) as validate:
                stage = update.stage_python_sdk_package(
                    root / "sdk", "1.0.0", self.version, runtime_archives=archives,
                )
                self.assertEqual([call.args[2].target for call in validate.call_args_list],
                                 list(integrity.PLATFORMS.values()))
            pin = stage / "src/openai_codex" / integrity.PIN_FILENAME
            for tag, expected in release_inventory.items():
                self.assertEqual(integrity.read_pin(pin, tag, version=self.version), expected)
