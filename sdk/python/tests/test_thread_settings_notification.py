import unittest

from openai_codex.client import CodexClient
from openai_codex.errors import CodexError
from openai_codex.generated.v2_all import (
    ThreadSettingsUpdatedNotification,
    ThreadSettingsUpdateRejectedNotification,
)
from openai_codex.models import UnknownNotification


class ThreadSettingsNotificationTests(unittest.TestCase):
    def test_routes_settings_rejection_as_typed_notification(self):
        client = CodexClient()
        params = {"threadId": "thread", "updateId": "update", "message": "not applied"}
        event = client._coerce_notification("thread/settings/updateRejected", params)

        self.assertEqual(event.method, "thread/settings/updateRejected")
        self.assertIsInstance(event.payload, ThreadSettingsUpdateRejectedNotification)
        self.assertEqual(event.payload.model_dump(by_alias=True), params)
        with self.assertRaisesRegex(CodexError, "Invalid payload for known notification"):
            client._coerce_notification(
                "thread/settings/updateRejected", {"threadId": "thread", "message": "no update id"}
            )

    def test_experimental_settings_notification_preserves_permission_profile(self):
        client = CodexClient()
        settings = {
            "cwd": "C:\\disposable",
            "approvalPolicy": "never",
            "collaborationMode": {"mode": "default", "settings": {"model": "fixture"}},
            "sandboxPolicy": {"type": "readOnly"},
            "model": "fixture",
            "modelProvider": "fixture",
        }
        profile = {
            "type": "managed",
            "network": "restricted",
            "file_system": {"type": "restricted", "entries": []},
        }

        for fields in ({}, {"permissionProfile": profile}):
            event = client._coerce_notification(
                "thread/settings/updated",
                {"threadId": "thread", "threadSettings": {**settings, **fields}},
            )
            self.assertIsInstance(event.payload, ThreadSettingsUpdatedNotification)
            result = event.payload.model_dump(mode="json", by_alias=True, exclude_unset=True)
            self.assertEqual(result["threadSettings"].get("permissionProfile"), fields.get("permissionProfile"))

    def test_does_not_publish_internal_notifications_as_typed(self):
        raw = CodexClient()._coerce_notification("rawResponseItem/completed", {"item": {}})
        self.assertIsInstance(raw.payload, UnknownNotification)
