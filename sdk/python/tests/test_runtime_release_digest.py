from __future__ import annotations

import hashlib
import importlib.util
import subprocess
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

_sdk_root = Path(__file__).resolve().parents[1]
_spec = importlib.util.spec_from_file_location("_runtime_setup", _sdk_root / "_runtime_setup.py")
assert _spec is not None and _spec.loader is not None
runtime = importlib.util.module_from_spec(_spec)
_spec.loader.exec_module(runtime)


class ReleaseDigestTests(unittest.TestCase):
    asset_name = "codex-package-x86_64-pc-windows-msvc.tar.gz"
    contents = b"disposable release asset"

    def metadata(self, *, include_digest=True):
        asset = {"id": 1, "name": self.asset_name}
        if include_digest:
            asset["digest"] = "sha256:" + hashlib.sha256(self.contents).hexdigest()
        return {"assets": [asset]}

    def download(self, root):
        return runtime._download_release_archive("0.149.0", root, self.asset_name, 100, _sdk_root)

    def fetch(self, contents):
        def download(_url, path, *_rest):
            path.write_bytes(contents)
            return subprocess.CompletedProcess([], 0)

        return download

    def test_download_requires_a_matching_metadata_digest(self):
        for contents in [self.contents, b"truncated test fixture"]:
            with (
                self.subTest(contents=contents),
                tempfile.TemporaryDirectory() as tmp,
                patch.object(runtime, "_release_metadata", return_value=self.metadata()),
                patch.object(runtime, "_fetch_release_url", side_effect=self.fetch(contents)),
                patch.object(runtime, "_github_token", return_value=None),
                patch.object(runtime.shutil, "which", return_value=None),
            ):
                root = Path(tmp)
                if contents != self.contents:
                    with self.assertRaisesRegex(runtime.RuntimeSetupError, "SHA-256 mismatch"):
                        self.download(root)
                    self.assertFalse((root / self.asset_name).exists())
                else:
                    self.assertEqual(self.download(root).read_bytes(), contents)

    def test_missing_digest_stops_before_download(self):
        with (
            tempfile.TemporaryDirectory() as tmp,
            patch.object(runtime, "_release_metadata", return_value=self.metadata(include_digest=False)),
            patch.object(runtime, "_fetch_release_url") as fetch,
        ):
            with self.assertRaisesRegex(runtime.RuntimeSetupError, "Could not find SHA-256"):
                self.download(Path(tmp))
            fetch.assert_not_called()

    def test_fallback_checks_the_same_digest(self):
        with (
            tempfile.TemporaryDirectory() as tmp,
            patch.object(runtime, "_release_metadata", return_value=self.metadata()),
            patch.object(runtime, "_github_token", return_value="disposable-test-token"),
            patch.object(runtime, "_fetch_release_url") as fetch,
        ):
            fetch.side_effect = [
                runtime.RuntimeSetupError("browser download failed"),
                self._fixture_result(Path(tmp)),
            ]
            self.assertEqual(self.download(Path(tmp)).read_bytes(), self.contents)
            self.assertTrue(fetch.call_args.args[3])

    def _fixture_result(self, directory):
        (directory / (self.asset_name + ".part")).write_bytes(self.contents)
        return subprocess.CompletedProcess([], 0)
