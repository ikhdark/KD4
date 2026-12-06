"""Exercise the public SDK against a disposable JSON-RPC stdio child."""

from __future__ import annotations

import asyncio
import json
import os
import sys
import tempfile
import unittest
from unittest.mock import patch


def _child() -> None:
    def send(**message):
        print(json.dumps(message), flush=True)

    cwd = os.getcwd()
    thread = {
        "id": "thread",
        "sessionId": "session",
        "cliVersion": "0.149.0",
        "cwd": cwd,
        "createdAt": 1,
        "updatedAt": 1,
        "ephemeral": False,
        "modelProvider": "fixture",
        "preview": "",
        "source": "appServer",
        "status": {"type": "idle"},
        "turns": [],
    }
    compaction_number = 0
    delayed_compaction = None
    delayed_ack = None

    def finish_compaction(turn_id):
        turn = {"id": turn_id, "items": [], "status": "inProgress"}
        send(method="turn/started", params={"threadId": "thread", "turn": turn})
        send(
            method="item/completed",
            params={
                "threadId": "thread",
                "turnId": turn_id,
                "completedAtMs": 1,
                "item": {"id": f"{turn_id}-item", "type": "contextCompaction"},
            },
        )
        send(
            method="turn/completed",
            params={"threadId": "thread", "turn": {**turn, "status": "completed"}},
        )

    for line in sys.stdin:
        request = json.loads(line)
        method = request["method"]
        params = request.get("params") or {}
        if method == "initialize":
            result = {
                "userAgent": "fixture/1.0 (Windows)",
                "codexHome": os.environ["CODEX_HOME"],
                "platformFamily": "windows",
                "platformOs": "windows",
                "buildInfo": {
                    "version": "1.0",
                    "commit": "fixture",
                    "dirty": "false",
                    "profile": "test",
                    "built": "now",
                },
                "runtimeInfo": {"installMethod": "explicit", "warnings": []},
                "serverCapabilities": {"enabledFeatures": ["fixture"]},
                "localWatermark": {"version": "1", "label": "fixture", "detail": "local"},
            }
            if os.environ.get("SDK_FIXTURE_LEGACY"):
                result = {
                    "userAgent": result["userAgent"],
                    "serverInfo": {"name": "legacy", "version": "0.149.0"},
                }
        elif method == "initialized":
            continue
        elif method == "model/list":
            approval_method = "item/commandExecution/requestApproval"
            send(id="fixture-approval", method=approval_method, params={"threadId": "thread"})
            reply = json.loads(next(sys.stdin))
            if reply.get("id") != "fixture-approval" or reply.get("result") != {
                "decision": os.environ.get("SDK_FIXTURE_APPROVAL", "decline")
            }:
                raise AssertionError(reply)
            result = {"data": [], "nextCursor": None}
        elif method == "thread/resume":
            send(method="fixture/request", params=params)
            result = {
                "thread": thread,
                "model": "fixture",
                "modelProvider": "fixture",
                "cwd": cwd,
                "approvalPolicy": "never",
                "sandbox": {"type": "dangerFullAccess"},
            }
            if "initialTurnsPage" in params:
                result["initialTurnsPage"] = {
                    "data": [{"id": "previous", "items": [], "status": "completed"}],
                    "nextCursor": "fixture-cursor",
                }
        elif method == "thread/compact/start":
            if params != {"threadId": "thread"}:
                raise AssertionError(params)
            compaction_number += 1
            turn_id = f"compact-{compaction_number}"
            timing = os.environ["SDK_FIXTURE_COMPACT"]
            if timing == "error-first" and compaction_number == 1:
                send(id=request["id"], error={"code": -32601, "message": "compaction rejected"})
                continue
            if timing == "withhold-first" and compaction_number == 1:
                delayed_ack = request["id"]
                delayed_compaction = turn_id
                send(method="fixture/compact-pending", params={})
                continue
            if timing == "mixed":
                finish_compaction("independent-turn")
            result = {} if timing == "old" else {"turnId": turn_id}
            if timing == "late":
                delayed_compaction = turn_id
            else:
                finish_compaction(turn_id)
        elif method == "fixture/finish-compact":
            if delayed_compaction is None:
                raise AssertionError("no outstanding compaction")
            finish_compaction(delayed_compaction)
            if delayed_ack is not None:
                send(id=delayed_ack, result={"turnId": delayed_compaction})
                delayed_ack = None
            delayed_compaction = None
            result = {}
        elif method == "fixture/block":
            send(method="fixture/ready", params={})
            continue  # Keep the caller's only ordinary RPC slot occupied.
        elif method == "thread/goal/set":
            if params != {"threadId": "thread", "status": "paused"}:
                raise AssertionError(params)
            result = {
                "goal": {
                    "createdAt": 1,
                    "objective": "fixture",
                    "status": "paused",
                    "threadId": "thread",
                    "timeUsedSeconds": 0,
                    "tokensUsed": 0,
                    "updatedAt": 1,
                }
            }
        elif method == "turn/start":
            if params.get("input") != [{"type": "text", "text": "hello"}]:
                raise AssertionError(params)
            turn = {"id": "turn", "items": [], "status": "inProgress"}
            send(method="fixture/global", params={"note": "not a turn event"})
            send(
                method="item/agentMessage/delta",
                params={"threadId": "thread", "turnId": "turn", "itemId": "item", "delta": "hi"},
            )
            send(
                method="item/completed",
                params={
                    "threadId": "thread",
                    "turnId": "turn",
                    "completedAtMs": 1,
                    "item": {
                        "type": "agentMessage",
                        "id": "item",
                        "text": "hi",
                        "phase": "final_answer",
                    },
                },
            )
            send(
                method="turn/completed",
                params={"threadId": "thread", "turn": {**turn, "status": "completed"}},
            )
            result = {"turn": turn}
        else:
            send(id=request["id"], error={"code": -32601, "message": "fixture: method not found"})
            continue
        send(id=request["id"], result=result)


if __name__ == "__main__" and sys.argv[1:] == ["--child"]:
    _child()
    sys.exit(0)


from openai_codex import AsyncCodex, Codex, CodexConfig  # noqa: E402
from openai_codex.async_client import AsyncCodexClient  # noqa: E402
from openai_codex.errors import CodexError, MethodNotFoundError, TransportClosedError  # noqa: E402
from openai_codex.generated.v2_all import (  # noqa: E402
    ThreadGoalSetResponse,
    ThreadGoalStatus,
    ThreadResumeInitialTurnsPageParams,
    TurnInterruptResponse,
    TurnsPage,
)


class _ChildSetup:
    def child_config(
        self, *,
        experimental: bool = True,
        legacy: bool = False,
        compact: str | None = None,
        routes: int | None = None,
        requests: int = 1,
        approval_decision: str = "decline",
        operation_timeout_s: float = 3,
    ) -> CodexConfig:
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        home = directory.name
        return CodexConfig(
            launch_args_override=(sys._base_executable, "-I", "-B", __file__, "--child"),
            cwd=home,
            env={
                "CODEX_HOME": home,
                "SDK_FIXTURE_LEGACY": "1" if legacy else "",
                "SDK_FIXTURE_COMPACT": compact or "",
                "SDK_FIXTURE_APPROVAL": approval_decision,
            },
            experimental_api=experimental,
            max_notification_routes=routes or (1 if compact else 256),
            max_in_flight_requests=requests,
            operation_timeout_s=operation_timeout_s,
            notification_timeout_s=3,
        )

    def assert_resume_wire(self, event, expected):
        self.assertEqual(event.method, "fixture/request")
        self.assertEqual(event.payload.params, {"threadId": "thread", **expected})

    def assert_initial_turns_page(self, thread):
        page = thread.initial_turns_page
        self.assertIsInstance(page, TurnsPage)
        self.assertEqual([turn.id for turn in page.data], ["previous"])
        self.assertEqual(page.next_cursor, "fixture-cursor")

    def assert_metadata(self, metadata, home):
        self.assertEqual(metadata.serverInfo.name, "fixture")
        self.assertEqual(metadata.serverInfo.version, "1.0")
        self.assertEqual(metadata.codexHome, home)
        self.assertEqual(metadata.buildInfo["commit"], "fixture")
        self.assertEqual(metadata.runtimeInfo["installMethod"], "explicit")
        self.assertEqual(metadata.serverCapabilities["enabledFeatures"], ["fixture"])
        self.assertEqual(metadata.localWatermark["detail"], "local")


class SyncSdkTests(_ChildSetup, unittest.TestCase):
    def test_public_client_can_reply_to_server_approval(self):
        def handler(method, params):
            self.assertEqual(method, "item/commandExecution/requestApproval")
            self.assertEqual(params, {"threadId": "thread"})
            return {"decision": "cancel"}

        with Codex(self.child_config(approval_decision="cancel"), approval_handler=handler) as codex:
            self.assertEqual(codex.models().data, [])

    def test_resume_preserves_the_requested_initial_turns_page(self):
        with Codex(self.child_config()) as codex:
            params = ThreadResumeInitialTurnsPageParams(limit=1)
            thread = codex.thread_resume("thread", initial_turns_page=params)
            self.assert_initial_turns_page(thread)
            self.assert_resume_wire(
                codex.next_notification(), {"excludeTurns": True, "initialTurnsPage": {"limit": 1}}
            )
            self.assertIsNone((codex.thread_resume("thread")).initial_turns_page)

    def test_explicit_resume_controls_override_only_the_default(self):
        with Codex(self.child_config()) as codex:
            self.assertEqual(codex.thread_resume("thread").id, "thread")
            self.assert_resume_wire(codex.next_notification(), {"excludeTurns": True})
            codex.thread_resume("thread", exclude_turns=False, service_tier=None)
            self.assert_resume_wire(
                codex.next_notification(), {"excludeTurns": False, "serviceTier": None}
            )
            codex.thread_resume("thread", exclude_turns=True)
            self.assert_resume_wire(codex.next_notification(), {"excludeTurns": True})
        with Codex(self.child_config(experimental=False, legacy=True)) as codex:
            codex.thread_resume("thread")
            self.assert_resume_wire(codex.next_notification(), {})
            self.assertEqual(codex.metadata.serverInfo.name, "legacy")

    def test_public_metadata(self):
        config = self.child_config()
        with Codex(config) as codex:
            self.assert_metadata(codex.metadata, config.cwd)

    def test_turn_retains_early_typed_notifications_and_separates_global(self):
        with Codex(self.child_config()) as codex:
            thread = codex.thread_resume("thread")
            codex.next_notification()
            result = thread.run("hello")
            self.assertEqual(result.final_response, "hi")
            self.assertEqual([item.root.id for item in result.items], ["item"])
            self.assertEqual(codex.next_notification().method, "fixture/global")

    def test_compact_releases_single_route_for_later_turns(self):
        for timing in ("early", "late"):
            with self.subTest(timing=timing), Codex(self.child_config(compact=timing)) as codex:
                thread = codex.thread_resume("thread")
                codex.next_notification()
                for index in range(1, 4):
                    self.assertEqual(thread.compact().turn_id, f"compact-{index}")
                    if timing == "late":
                        # The live, abandoned compaction still counts until its terminal.
                        with self.assertRaisesRegex(CodexError, "notification route limit exceeded"):
                            thread.run("hello")
                        codex._client.request(
                            "fixture/finish-compact", None, response_model=TurnInterruptResponse
                        )
                self.assertEqual(thread.run("hello").final_response, "hi")
                self.assertEqual(codex.next_notification().method, "fixture/global")

    def test_compact_keeps_low_level_early_events_and_old_empty_ack(self):
        for timing in ("early", "old"):
            with self.subTest(timing=timing), Codex(self.child_config(compact=timing)) as codex:
                thread = codex.thread_resume("thread")
                codex.next_notification()
                # New low-level requests retain early notifications. The public
                # method must also preserve them when an older peer has no ID.
                if timing == "old":
                    ack = thread.compact()
                    self.assertIsNone(ack.turn_id)
                    self.assertEqual(ack.model_dump(exclude_unset=True), {})
                else:
                    self.assertEqual(codex._client.thread_compact(thread.id).turn_id, "compact-1")
                with self.assertRaisesRegex(CodexError, "notification route limit exceeded"):
                    thread.run("hello")
                completed = codex._client.wait_for_turn_completed("compact-1")
                self.assertEqual(completed.turn.id, "compact-1")
                self.assertEqual(thread.run("hello").final_response, "hi")

    def test_compact_uses_ack_id_not_another_terminal_from_the_same_thread(self):
        with Codex(self.child_config(compact="mixed", routes=2)) as codex:
            thread = codex.thread_resume("thread")
            codex.next_notification()
            self.assertEqual(thread.compact().turn_id, "compact-1")
            self.assertEqual(thread.run("hello").final_response, "hi")
            completed = codex._client.wait_for_turn_completed("independent-turn")
            self.assertEqual(completed.turn.id, "independent-turn")

    def test_compact_request_error_releases_reservation(self):
        with Codex(self.child_config(compact="error-first")) as codex:
            thread = codex.thread_resume("thread")
            codex.next_notification()
            with self.assertRaisesRegex(MethodNotFoundError, "compaction rejected"):
                thread.compact()
            self.assertEqual(thread.compact().turn_id, "compact-2")
            self.assertEqual(thread.run("hello").final_response, "hi")

    def test_compact_timeout_can_still_retire_exact_late_ack(self):
        config = self.child_config(
            compact="withhold-first", requests=2, operation_timeout_s=1,
        )
        with Codex(config) as codex:
            thread = codex.thread_resume("thread")
            codex.next_notification()
            with self.assertRaises(TimeoutError):
                thread.compact()
            self.assertEqual(codex.next_notification().method, "fixture/compact-pending")
            codex._client.request(
                "fixture/finish-compact", None, response_model=TurnInterruptResponse
            )
            self.assertEqual(thread.run("hello").final_response, "hi")


class AsyncSdkTests(_ChildSetup, unittest.IsolatedAsyncioTestCase):
    async def test_public_client_can_reply_to_server_approval(self):
        def handler(method, params):
            self.assertEqual(method, "item/commandExecution/requestApproval")
            self.assertEqual(params, {"threadId": "thread"})
            return {"decision": "cancel"}

        config = self.child_config(approval_decision="cancel")
        async with AsyncCodex(config, approval_handler=handler) as codex:
            self.assertEqual((await codex.models()).data, [])

    async def test_default_server_approval_still_fails_closed(self):
        async with AsyncCodex(self.child_config()) as codex:
            self.assertEqual((await codex.models()).data, [])

    async def test_resume_preserves_the_requested_initial_turns_page(self):
        async with AsyncCodex(self.child_config()) as codex:
            params = ThreadResumeInitialTurnsPageParams(limit=1)
            thread = await codex.thread_resume("thread", initial_turns_page=params)
            self.assert_initial_turns_page(thread)
            self.assert_resume_wire(
                await codex.next_notification(), {"excludeTurns": True, "initialTurnsPage": {"limit": 1}}
            )
            self.assertIsNone((await codex.thread_resume("thread")).initial_turns_page)

    async def test_explicit_resume_controls_override_only_the_default(self):
        async with AsyncCodex(self.child_config()) as codex:
            self.assertEqual((await codex.thread_resume("thread")).id, "thread")
            self.assert_resume_wire(await codex.next_notification(), {"excludeTurns": True})
            await codex.thread_resume("thread", exclude_turns=False, service_tier=None)
            self.assert_resume_wire(
                await codex.next_notification(), {"excludeTurns": False, "serviceTier": None}
            )
            await codex.thread_resume("thread", exclude_turns=True)
            self.assert_resume_wire(await codex.next_notification(), {"excludeTurns": True})
        async with AsyncCodex(self.child_config(experimental=False, legacy=True)) as codex:
            await codex.thread_resume("thread")
            self.assert_resume_wire(await codex.next_notification(), {})
            self.assertEqual(codex.metadata.serverInfo.name, "legacy")

    async def test_public_metadata(self):
        config = self.child_config()
        async with AsyncCodex(config) as codex:
            self.assert_metadata(codex.metadata, config.cwd)

    async def test_turn_retains_early_typed_notifications_and_separates_global(self):
        async with AsyncCodex(self.child_config()) as codex:
            thread = await codex.thread_resume("thread")
            await codex.next_notification()
            result = await thread.run("hello")
            self.assertEqual(result.final_response, "hi")
            self.assertEqual([item.root.id for item in result.items], ["item"])
            self.assertEqual((await codex.next_notification()).method, "fixture/global")

    async def test_compact_releases_single_route_for_later_turns(self):
        for timing in ("early", "late"):
            with self.subTest(timing=timing):
                async with AsyncCodex(self.child_config(compact=timing)) as codex:
                    thread = await codex.thread_resume("thread")
                    await codex.next_notification()
                    for index in range(1, 4):
                        ack = await thread.compact()
                        self.assertEqual(ack.turn_id, f"compact-{index}")
                        if timing == "late":
                            await codex._client.request(
                                "fixture/finish-compact", None, response_model=TurnInterruptResponse
                            )
                    self.assertEqual((await thread.run("hello")).final_response, "hi")
                    self.assertEqual((await codex.next_notification()).method, "fixture/global")

    async def test_compact_keeps_async_low_level_events_and_old_empty_ack(self):
        for timing in ("early", "old"):
            with self.subTest(timing=timing):
                async with AsyncCodex(self.child_config(compact=timing)) as codex:
                    thread = await codex.thread_resume("thread")
                    await codex.next_notification()
                    if timing == "old":
                        ack = await thread.compact()
                        self.assertIsNone(ack.turn_id)
                        self.assertEqual(ack.model_dump(exclude_unset=True), {})
                    else:
                        ack = await codex._client.thread_compact(thread.id)
                        self.assertEqual(ack.turn_id, "compact-1")
                    with self.assertRaisesRegex(CodexError, "notification route limit exceeded"):
                        await thread.run("hello")
                    completed = await codex._client.wait_for_turn_completed("compact-1")
                    self.assertEqual(completed.turn.id, "compact-1")
                    self.assertEqual((await thread.run("hello")).final_response, "hi")

    async def test_compact_cancellation_can_still_retire_exact_late_ack(self):
        async with AsyncCodex(self.child_config(compact="withhold-first", requests=2)) as codex:
            thread = await codex.thread_resume("thread")
            await codex.next_notification()
            loop = asyncio.get_running_loop()
            handed_off = asyncio.Event()
            sync = codex._client._sync
            retain = sync._retain_late_compaction_ack

            def retain_and_signal(*args):
                transferred = retain(*args)
                if transferred:
                    loop.call_soon_threadsafe(handed_off.set)
                return transferred

            with patch.object(sync, "_retain_late_compaction_ack", retain_and_signal):
                compacting = asyncio.create_task(thread.compact())
                self.assertEqual((await codex.next_notification()).method, "fixture/compact-pending")
                compacting.cancel()
                with self.assertRaises(asyncio.CancelledError):
                    await compacting
                # Force the real child to ack only after cancellation transferred the waiter.
                await asyncio.wait_for(handed_off.wait(), timeout=3)
                await codex._client.request(
                    "fixture/finish-compact", None, response_model=TurnInterruptResponse
                )
                self.assertEqual((await thread.run("hello")).final_response, "hi")

    async def test_compact_pending_when_transport_closes_does_not_survive_restart(self):
        async with AsyncCodex(self.child_config(compact="withhold-first")) as codex:
            thread = await codex.thread_resume("thread")
            await codex.next_notification()
            old_router = codex._client._sync._router
            compacting = asyncio.create_task(thread.compact())
            self.assertEqual((await codex.next_notification()).method, "fixture/compact-pending")
            await codex.close()
            with self.assertRaises(TransportClosedError):
                await compacting
            self.assertFalse(old_router._unobserved_compaction_starts)
            self.assertFalse(old_router._start_reservations)
            fresh_thread = await codex.thread_resume("thread")
            self.assertEqual((await codex.next_notification()).method, "fixture/request")
            self.assertEqual((await fresh_thread.run("hello")).final_response, "hi")

    async def test_goal_pause_uses_control_capacity_on_all_public_paths(self):
        async with AsyncCodexClient(self.child_config()) as client:
            await client.initialize()
            blocked = asyncio.create_task(
                client.request("fixture/block", None, response_model=TurnInterruptResponse)
            )
            try:
                self.assertEqual((await client.next_notification()).method, "fixture/ready")
                payload = {"threadId": "thread", "status": "paused"}
                actions = (
                    lambda: client.pause_goal("thread"),
                    lambda: client.request(
                        "thread/goal/set", payload, response_model=ThreadGoalSetResponse
                    ),
                    lambda: client.request_with_retry_on_overload(
                        "thread/goal/set", payload, response_model=ThreadGoalSetResponse
                    ),
                    lambda: client.thread_goal_set("thread", status=ThreadGoalStatus.paused),
                )
                for action in actions:
                    with self.subTest(action=action):
                        self.assertIs((await action()).goal.status, ThreadGoalStatus.paused)
            finally:
                blocked.cancel()
                with self.assertRaises(asyncio.CancelledError):
                    await blocked
        async with AsyncCodexClient(self.child_config()) as client:
            await client.initialize()
            with self.assertRaisesRegex(MethodNotFoundError, "method not found"):
                await client.request("fixture/missing", None, response_model=TurnInterruptResponse)


if __name__ == "__main__":
    unittest.main()
