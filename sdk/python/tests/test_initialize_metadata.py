import unittest

from openai_codex._initialize_metadata import validate_initialize_metadata
from openai_codex.types import InitializeResponse


class InitializeMetadataTests(unittest.TestCase):
    def test_retains_current_wire_metadata(self):
        result = {
            "userAgent": "codex/1.2.3 (Windows)",
            "platformFamily": "windows",
            "platformOs": "windows",
            "codexHome": r"C:\isolated\codex",
            "buildInfo": {
                "version": "1.2.3",
                "commit": "commit",
                "dirty": "clean",
                "profile": "release",
                "built": "test",
            },
            "runtimeInfo": {"executablePath": None, "warnings": [], "localBinaryMatch": False},
            "serverCapabilities": {"enabledFeatures": []},
            "localWatermark": {"version": "1.2.3", "label": "test", "detail": "fixture"},
        }
        metadata = validate_initialize_metadata(InitializeResponse.model_validate(result))
        self.assertEqual(
            metadata.model_dump(),
            {**result, "serverInfo": {"name": "codex", "version": "1.2.3"}},
        )

    def test_preserves_legacy_identity_and_optional_provenance(self):
        metadata = validate_initialize_metadata(
            InitializeResponse.model_validate(
                {"userAgent": "legacy/1.2.3", "serverInfo": {"name": " explicit ", "version": "2"}}
            )
        )
        self.assertEqual(metadata.serverInfo.model_dump(), {"name": "explicit", "version": "2"})
        self.assertIsNone(metadata.codexHome)
        self.assertIsNone(metadata.buildInfo)
        self.assertIsNone(metadata.runtimeInfo)
        self.assertIsNone(metadata.serverCapabilities)
        self.assertIsNone(metadata.localWatermark)
