from __future__ import annotations

import asyncio
import logging
import sys
import threading
import time
from collections import deque
from concurrent.futures import Future
from contextlib import nullcontext
from typing import AsyncIterator, Callable, ParamSpec, TypeVar

from pydantic import BaseModel

from ._goal import _GoalOperationState
from ._run import _raise_for_failed_turn
from .client import ApprovalHandler, CodexClient, CodexConfig, _is_control_request, _Operation
from .errors import CodexError, InvalidRequestError, TransportClosedError
from .generated.v2_all import (
    AccountLoginCompletedNotification,
    AgentMessageDeltaNotification,
    CancelLoginAccountResponse,
    ChatgptDeviceCodeLoginAccountResponse,
    ChatgptLoginAccountResponse,
    GetAccountParams as V2GetAccountParams,
    GetAccountResponse,
    LoginAccountParams as V2LoginAccountParams,
    LoginAccountResponse,
    LogoutAccountResponse,
    ModelListResponse,
    ThreadArchiveResponse,
    ThreadCompactStartResponse,
    ThreadForkParams as V2ThreadForkParams,
    ThreadForkResponse,
    ThreadGoalClearResponse,
    ThreadGoalSetResponse,
    ThreadGoalStatus,
    ThreadListParams as V2ThreadListParams,
    ThreadListResponse,
    ThreadReadResponse,
    ThreadResumeParams as V2ThreadResumeParams,
    ThreadResumeResponse,
    ThreadSetNameResponse,
    ThreadStartParams as V2ThreadStartParams,
    ThreadStartResponse,
    ThreadUnarchiveResponse,
    TurnCompletedNotification,
    TurnInterruptResponse,
    TurnStartParams as V2TurnStartParams,
    TurnStartResponse,
    TurnSteerResponse,
)
from .models import InitializeResponse, JsonObject, Notification

ModelT = TypeVar("ModelT", bound=BaseModel)
ParamsT = ParamSpec("ParamsT")
ReturnT = TypeVar("ReturnT")
_LOGGER = logging.getLogger(__name__)


def _consume_background_future_result(future: Future[ReturnT]) -> None:
    """Retrieve a detached worker result so late failures are not reported as unhandled."""
    try:
        future.result()
    except BaseException:
        pass


class _RpcWorkers:
    """Reusable bounded workers that cannot keep Python alive at shutdown."""

    def __init__(self, limit: int, name: str) -> None:
        self._limit = limit
        self._name = name
        self._condition = threading.Condition()
        self._queued: deque[Callable[[], None]] = deque()
        self._workers = 0
        self._running = 0

    def submit(self, operation: Callable[[], None]) -> None:
        with self._condition:
            if len(self._queued) >= self._limit:
                raise CodexError("async worker queue limit exceeded")
            if self._running + len(self._queued) >= self._workers and self._workers < self._limit:
                worker = threading.Thread(target=self._run, name=self._name, daemon=True)
                # Start before enqueueing so failure cannot leave orphaned work.
                worker.start()
                self._workers += 1
            self._queued.append(operation)
            self._condition.notify()

    def _run(self) -> None:
        while True:
            with self._condition:
                if not self._condition.wait_for(lambda: bool(self._queued), timeout=30.0):
                    self._workers -= 1
                    return
                operation = self._queued.popleft()
                self._running += 1
            try:
                operation()
            finally:
                with self._condition:
                    self._running -= 1
                # Don't keep the last operation, client, or result alive while idle.
                del operation


class AsyncCodexClient:
    """Async wrapper around CodexClient using thread offloading."""

    def __init__(
        self, config: CodexConfig | None = None, *, approval_handler: ApprovalHandler | None = None
    ) -> None:
        """Use the sync client's optional synchronous server-request handler."""
        self._sync = CodexClient(config=config, approval_handler=approval_handler)
        self._worker_slots = threading.BoundedSemaphore(self._sync.config.max_in_flight_requests)
        self._control_slots = threading.BoundedSemaphore(self._sync.config.max_control_requests)
        self._close_slot = threading.BoundedSemaphore(1)
        # Submission is gated by the corresponding semaphore, so none of
        # these internal queues can grow with cancelled or saturated callers.
        self._workers = _RpcWorkers(self._sync.config.max_in_flight_requests, "codex-async-rpc")
        self._controls = _RpcWorkers(self._sync.config.max_control_requests, "codex-async-control")
        self._shutdown = _RpcWorkers(1, "codex-async-close")

    @property
    def process_epoch(self) -> int:
        """Return the wrapped transport generation."""
        return self._sync.process_epoch

    async def __aenter__(self) -> "AsyncCodexClient":
        """Start the Codex process when entering an async context."""
        await self.start()
        return self

    async def __aexit__(self, _exc_type, _exc, _tb) -> None:
        """Close the Codex process when leaving an async context."""
        await self.close()

    async def _call_sync(
        self,
        fn: Callable[ParamsT, ReturnT],
        /,
        *args: ParamsT.args,
        **kwargs: ParamsT.kwargs,
    ) -> ReturnT:
        """Run a blocking sync-client operation without blocking the event loop."""
        return await self._run_sync(lambda: fn(*args, **kwargs))

    async def _run_sync(
        self,
        fn: Callable[[], ReturnT],
        on_cancel: Callable[[ReturnT], None] | None = None,
        *,
        shutdown: bool = False,
        expected_epoch: int | None = None,
        control: bool = False,
    ) -> ReturnT:
        slots = self._close_slot if shutdown else (
            self._control_slots if control else self._worker_slots
        )
        if not slots.acquire(blocking=False):
            raise CodexError("async worker limit exceeded")
        operation: Future[tuple[float, ReturnT]] = Future()
        exited: Future[None] = Future()
        cancelled = threading.Event()
        delivered = threading.Event()
        delivery_lock = threading.Lock()
        timeout = (
            self._sync.config.shutdown_timeout_s + 1
            if shutdown
            else self._sync.config.operation_timeout_s
        )
        deadline = time.monotonic() + timeout

        def run_operation() -> None:
            owner = None
            try:
                with nullcontext() if shutdown else self._sync._operation(
                    cancelled, rpc_control=control, expected_epoch=expected_epoch, deadline=deadline
                ) as owner:
                    result = fn()
                operation.set_result((time.monotonic(), result))
                if on_cancel is not None:
                    # The same admitted worker owns late-result cleanup. No
                    # unbounded cleanup threads, even if cancellation races delivery.
                    if not delivered.wait(max(0.0, deadline - time.monotonic())):
                        with delivery_lock:
                            if not delivered.is_set():
                                cancelled.set()
                    if cancelled.is_set():
                        assert owner is not None
                        with self._sync._cleanup_operation(owner):
                            on_cancel(result)
            except BaseException as exc:
                if not operation.done():
                    operation.set_exception(exc)
                else:
                    # Result delivery and cleanup settlement are independent.
                    # Keep this synchronous and bounded; never retain tracebacks
                    # or schedule another worker after the caller has left.
                    try:
                        _LOGGER.error(
                            "Background SDK cleanup failed (epoch=%s, error=%s)",
                            owner.epoch if owner is not None else None,
                            type(exc).__name__,
                        )
                    except BaseException:
                        try:
                            sys.stderr.write("Background SDK cleanup failed; logging unavailable\n")
                        except BaseException:
                            pass
            finally:
                slots.release()
                exited.set_result(None)

        try:
            executor = self._shutdown if shutdown else self._controls if control else self._workers
            executor.submit(run_operation)
        except BaseException:
            slots.release()
            raise
        wrapped = asyncio.wrap_future(operation)
        worker_exited = asyncio.wrap_future(exited)
        try:
            # asyncio.wait leaves the RPC future owned by its worker. In
            # particular, cancellation racing a ready result is propagated on
            # Python 3.10, where wait_for can return that result instead.
            done, _ = await asyncio.wait((wrapped,), timeout=max(0.0, deadline - time.monotonic()))
            # The concurrent future can already be settled while its result
            # is still queued for transfer to the event loop.
            if not done and not operation.done():
                raise TimeoutError("operation deadline exceeded")
            completed_at, result = await wrapped
            if completed_at >= deadline:
                raise TimeoutError("operation deadline exceeded")
        except (asyncio.CancelledError, TimeoutError):
            cancelled.set()
            # Response waits detach independently; only an ambiguous in-progress
            # pipe write fails the shared transport. Workers still retain their
            # bounded slot until cancellation/late-start cleanup settles.
            operation.add_done_callback(_consume_background_future_result)
            wrapped.add_done_callback(lambda done: None if done.cancelled() else done.exception())
            raise
        else:
            # Commit delivery only if the worker has not claimed cleanup.
            with delivery_lock:
                if cancelled.is_set():
                    raise TimeoutError("operation delivery deadline exceeded")
                delivered.set()
            # After commit the worker only has to release admission. Neither
            # the RPC deadline nor task cancellation can revoke this result.
            while True:
                try:
                    await asyncio.shield(worker_exited)
                    break
                except asyncio.CancelledError:
                    continue
            return result
        finally:
            delivered.set()

    async def start(self) -> None:
        """Start the wrapped sync client in a worker thread."""
        def cleanup(created: bool) -> None:
            if created:
                self._sync.close()

        await self._run_sync(self._sync._start_process, cleanup)

    async def close(self) -> None:
        """Close the wrapped sync client in a worker thread."""
        await self._run_sync(self._sync.close, shutdown=True)

    async def initialize(
        self, *, notification_opt_outs: tuple[str, ...] = ()
    ) -> InitializeResponse:
        """Initialize the Codex session."""
        return await self._call_sync(
            lambda: self._sync.initialize(notification_opt_outs=notification_opt_outs)
        )

    def register_turn_notifications(self, turn_id: str) -> None:
        """Register a turn notification queue on the wrapped sync client."""
        self._sync.register_turn_notifications(turn_id)

    def register_login_notifications(self, login_id: str) -> None:
        """Register a login notification queue on the wrapped sync client."""
        self._sync.register_login_notifications(login_id)

    def unregister_login_notifications(self, login_id: str) -> None:
        """Unregister a login notification queue on the wrapped sync client."""
        self._sync.unregister_login_notifications(login_id)

    def unregister_turn_notifications(self, turn_id: str) -> None:
        """Unregister a turn notification queue on the wrapped sync client."""
        self._sync.unregister_turn_notifications(turn_id)

    def register_goal_operation(self, thread_id: str) -> _GoalOperationState:
        """Register a logical goal route on the wrapped sync client."""
        return self._sync.register_goal_operation(thread_id)

    def unregister_goal_operation(self, state: _GoalOperationState) -> None:
        """Release one logical goal route."""
        self._sync.unregister_goal_operation(state)

    async def request(
        self,
        method: str,
        params: JsonObject | None,
        *,
        response_model: type[ModelT],
    ) -> ModelT:
        """Send a typed JSON-RPC request through the wrapped sync client."""
        return await self._run_sync(
            lambda: self._sync.request(method, params, response_model=response_model),
            control=_is_control_request(method, params),
        )

    async def account_login_start(
        self,
        params: V2LoginAccountParams | JsonObject,
    ) -> LoginAccountResponse:
        """Start one account login attempt through the wrapped sync client."""
        def cleanup(result: LoginAccountResponse) -> None:
            if isinstance(
                result.root, ChatgptLoginAccountResponse | ChatgptDeviceCodeLoginAccountResponse
            ):
                self._sync.unregister_login_notifications(result.root.login_id)

        return await self._run_sync(lambda: self._sync.account_login_start(params), cleanup)

    async def account_login_cancel(self, login_id: str) -> CancelLoginAccountResponse:
        """Cancel one active account login attempt through the wrapped sync client."""
        return await self._call_sync(self._sync.account_login_cancel, login_id)

    async def account_read(
        self,
        params: V2GetAccountParams | JsonObject | None = None,
    ) -> GetAccountResponse:
        """Read current account state through the wrapped sync client."""
        return await self._call_sync(self._sync.account_read, params)

    async def account_logout(self) -> LogoutAccountResponse:
        """Clear the active account session through the wrapped sync client."""
        return await self._call_sync(self._sync.account_logout)

    async def thread_start(
        self, params: V2ThreadStartParams | JsonObject | None = None
    ) -> ThreadStartResponse:
        """Start a thread using the wrapped sync client."""
        return await self._call_sync(self._sync.thread_start, params)

    async def thread_resume(
        self,
        thread_id: str,
        params: V2ThreadResumeParams | JsonObject | None = None,
    ) -> ThreadResumeResponse:
        """Resume a thread using the wrapped sync client."""
        return await self._call_sync(self._sync.thread_resume, thread_id, params)

    async def thread_list(
        self, params: V2ThreadListParams | JsonObject | None = None
    ) -> ThreadListResponse:
        """List threads using the wrapped sync client."""
        return await self._call_sync(self._sync.thread_list, params)

    async def thread_read(self, thread_id: str, include_turns: bool = False) -> ThreadReadResponse:
        """Read a thread using the wrapped sync client."""
        return await self._call_sync(self._sync.thread_read, thread_id, include_turns)

    async def thread_fork(
        self,
        thread_id: str,
        params: V2ThreadForkParams | JsonObject | None = None,
    ) -> ThreadForkResponse:
        """Fork a thread using the wrapped sync client."""
        return await self._call_sync(self._sync.thread_fork, thread_id, params)

    async def thread_archive(self, thread_id: str) -> ThreadArchiveResponse:
        """Archive a thread using the wrapped sync client."""
        return await self._call_sync(self._sync.thread_archive, thread_id)

    async def thread_unarchive(self, thread_id: str) -> ThreadUnarchiveResponse:
        """Unarchive a thread using the wrapped sync client."""
        return await self._call_sync(self._sync.thread_unarchive, thread_id)

    async def thread_set_name(self, thread_id: str, name: str) -> ThreadSetNameResponse:
        """Rename a thread using the wrapped sync client."""
        return await self._call_sync(self._sync.thread_set_name, thread_id, name)

    async def thread_compact(self, thread_id: str) -> ThreadCompactStartResponse:
        """Start compaction and retain its turn notifications for late attach."""
        return await self._call_sync(self._sync.thread_compact, thread_id)

    async def _thread_compact_unobserved(self, thread_id: str) -> ThreadCompactStartResponse:
        return await self._call_sync(self._sync._thread_compact_unobserved, thread_id)

    async def thread_goal_clear(self, thread_id: str) -> ThreadGoalClearResponse:
        """Clear the persisted goal through the wrapped sync client."""
        return await self._call_sync(self._sync.thread_goal_clear, thread_id)

    async def thread_goal_set(
        self,
        thread_id: str,
        *,
        objective: str | None = None,
        status: ThreadGoalStatus | None = None,
    ) -> ThreadGoalSetResponse:
        """Create or update a persisted goal through the wrapped sync client."""
        if objective is None and status is ThreadGoalStatus.paused:
            return await self.pause_goal(thread_id)
        return await self._call_sync(
            self._sync.thread_goal_set,
            thread_id,
            objective=objective,
            status=status,
        )

    async def pause_goal(self, thread_id: str) -> ThreadGoalSetResponse:
        """Pause the active goal through the wrapped sync client."""
        return await self._run_sync(lambda: self._sync.pause_goal(thread_id), control=True)

    async def cancel_goal_operation(self, state: _GoalOperationState) -> None:
        """Stop continuation work after a logical goal operation is cancelled."""
        await self._run_sync(lambda: self._sync.cancel_goal_operation(state), control=True)

    async def start_goal_operation(
        self,
        thread_id: str,
        objective: str,
    ) -> tuple[_GoalOperationState, str]:
        """Start a logical goal through the wrapped sync client."""

        def cleanup(result: tuple[_GoalOperationState, str]) -> None:
            state, _ = result
            try:
                self._sync.cancel_goal_operation(state)
            finally:
                state.finish()
                self._sync.unregister_goal_operation(state)

        return await self._run_sync(
            lambda: self._sync.start_goal_operation(thread_id, objective),
            cleanup,
        )

    async def turn_start(
        self,
        thread_id: str,
        input_items: list[JsonObject] | JsonObject | str,
        params: V2TurnStartParams | JsonObject | None = None,
    ) -> TurnStartResponse:
        """Start a turn using the wrapped sync client."""
        started, _ = await self._turn_start_owned(thread_id, input_items, params)
        return started

    async def _turn_start_owned(
        self,
        thread_id: str,
        input_items: list[JsonObject] | JsonObject | str,
        params: V2TurnStartParams | JsonObject | None = None,
    ) -> tuple[TurnStartResponse, _Operation]:
        def cleanup(result: tuple[TurnStartResponse, _Operation]) -> None:
            started, _ = result
            operation = self._sync._operation_local.current
            try:
                # Reuse the admitted ordinary worker but obtain the same
                # reserved control capacity as an explicit interrupt.
                if not self._control_slots.acquire(
                    timeout=max(0.0, operation.deadline - time.monotonic())
                ):
                    raise TimeoutError("late turn interrupt admission deadline exceeded")
                try:
                    if not self._sync._control_slots.acquire(
                        timeout=max(0.0, operation.deadline - time.monotonic())
                    ):
                        raise TimeoutError("late turn interrupt operation deadline exceeded")
                    try:
                        self._sync.turn_interrupt(thread_id, started.turn.id)
                    finally:
                        self._sync._control_slots.release()
                finally:
                    self._control_slots.release()
            except (TransportClosedError, InvalidRequestError):
                pass
            finally:
                self._sync.unregister_turn_notifications(started.turn.id)

        try:
            return await self._run_sync(
                lambda: self._sync._turn_start_owned(thread_id, input_items, params),
                cleanup,
            )
        except TimeoutError as exc:
            raise TimeoutError(
                "turn/start exceeded its deadline; acceptance may be indeterminate"
            ) from exc

    async def turn_interrupt(self, thread_id: str, turn_id: str) -> TurnInterruptResponse:
        """Interrupt a turn using the wrapped sync client."""
        return await self._run_sync(
            lambda: self._sync.turn_interrupt(thread_id, turn_id), control=True
        )

    async def turn_steer(
        self,
        thread_id: str,
        expected_turn_id: str,
        input_items: list[JsonObject] | JsonObject | str,
        *,
        client_user_message_id: str | None = None,
    ) -> TurnSteerResponse:
        """Send steering input to a turn using the wrapped sync client."""
        return await self._run_sync(
            lambda: self._sync.turn_steer(
                thread_id,
                expected_turn_id,
                input_items,
                client_user_message_id=client_user_message_id,
            ),
            control=True,
        )

    async def model_list(self, include_hidden: bool = False) -> ModelListResponse:
        """List models using the wrapped sync client."""
        return await self._call_sync(self._sync.model_list, include_hidden)

    async def request_with_retry_on_overload(
        self,
        method: str,
        params: JsonObject | None,
        *,
        response_model: type[ModelT],
        max_attempts: int = 3,
        initial_delay_s: float = 0.25,
        max_delay_s: float = 2.0,
    ) -> ModelT:
        """Retry explicit replayable overloads for a raw request.

        Use turn_start() for lifecycle starts that need notification ownership
        and late acknowledgment handling; this helper does not provide either.
        """
        return await self._run_sync(
            lambda: self._sync.request_with_retry_on_overload(
                method, params, response_model=response_model, max_attempts=max_attempts,
                initial_delay_s=initial_delay_s, max_delay_s=max_delay_s,
            ),
            control=_is_control_request(method, params),
        )

    async def next_notification(self) -> Notification:
        """Wait for a global notification within the configured notification budget."""
        return await self._sync._router.global_notification_queue().get_async()

    async def next_login_notification(self, login_id: str) -> Notification:
        """Wait for the next notification routed to one login attempt."""
        return await self._sync._router.login_notification_queue(login_id).get_async()

    async def next_turn_notification(self, turn_id: str) -> Notification:
        """Wait for the next notification routed to one turn."""
        with self._sync._router.consume_turn(turn_id, register=False) as notifications:
            return await notifications.get_async()

    async def next_goal_notification(self, state: _GoalOperationState) -> Notification:
        """Wait for the next notification in a logical goal turn."""
        return await state._notifications.get_async()

    async def wait_for_login_completed(
        self,
        login_id: str,
    ) -> AccountLoginCompletedNotification:
        """Wait for the completion notification routed to one login attempt."""
        router = self._sync._router
        router.register_login(login_id)
        try:
            while True:
                notification = await router.login_notification_queue(login_id).get_async()
                if (
                    notification.method == "account/login/completed"
                    and isinstance(notification.payload, AccountLoginCompletedNotification)
                    and notification.payload.login_id == login_id
                ):
                    return notification.payload
        finally:
            router.unregister_login(login_id)

    async def wait_for_turn_completed(self, turn_id: str) -> TurnCompletedNotification:
        """Wait for the completion notification routed to one turn."""
        router = self._sync._router
        with router.consume_turn(turn_id) as notifications:
            try:
                while True:
                    notification = await notifications.get_async()
                    if (
                        notification.method == "turn/completed"
                        and isinstance(notification.payload, TurnCompletedNotification)
                        and notification.payload.turn.id == turn_id
                    ):
                        return notification.payload
            finally:
                router.unregister_turn(turn_id)

    async def stream_text(
        self,
        thread_id: str,
        text: str,
        params: V2TurnStartParams | JsonObject | None = None,
        *,
        cancel_on_close: bool = False,
    ) -> AsyncIterator[AgentMessageDeltaNotification]:
        """Start one turn and yield its text deltas, not its final result.

        Failed turns raise and interrupted turns end normally. Do not use
        normal iterator exhaustion as proof of success. Use a turn handle
        for raw progress and completion events, or use its run() to collect
        a final result instead of starting another turn.
        """
        started, origin = await self._turn_start_owned(thread_id, text, params)
        turn_id = started.turn.id
        with origin.router.consume_turn(turn_id, register=False) as notifications:
            completed = failed = False
            try:
                while True:
                    notification = await notifications.get_async()
                    if (
                        notification.method == "item/agentMessage/delta"
                        and isinstance(notification.payload, AgentMessageDeltaNotification)
                        and notification.payload.turn_id == turn_id
                        and notification.payload.thread_id == thread_id
                    ):
                        yield notification.payload
                        continue
                    if (
                        notification.method == "turn/completed"
                        and isinstance(notification.payload, TurnCompletedNotification)
                        and notification.payload.turn.id == turn_id
                    ):
                        if notification.payload.thread_id != thread_id:
                            raise CodexError("turn completion returned a different thread")
                        completed = True
                        _raise_for_failed_turn(notification.payload.turn, thread_id=thread_id)
                        break
            except GeneratorExit:
                raise
            except BaseException:
                failed = True
                raise
            finally:
                try:
                    if cancel_on_close and not completed:
                        await self._run_sync(
                            lambda: self._sync.turn_interrupt(thread_id, turn_id),
                            expected_epoch=origin.epoch,
                            control=True,
                        )
                except BaseException:
                    if not failed:
                        raise
                finally:
                    origin.router.unregister_turn(turn_id)
