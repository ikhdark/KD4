import json
import logging
import os
import queue
import re
import subprocess
import threading
import time
import uuid
from _thread import LockType
from contextlib import contextmanager, nullcontext
from dataclasses import dataclass, field
from pathlib import Path
from typing import Callable, Iterator, TypeVar

from pydantic import BaseModel

from ._goal import _GoalOperationState
from ._message_router import MessageRouter
from ._run import _raise_for_failed_turn
from ._version import __version__ as SDK_VERSION
from .errors import CodexError, InvalidRequestError, MethodNotFoundError, TransportClosedError
from .generated.notification_registry import NOTIFICATION_MODELS
from .generated.v2_all import (
    AccountLoginCompletedNotification,
    AgentMessageDeltaNotification,
    CancelLoginAccountResponse,
    ChatgptDeviceCodeLoginAccountResponse,
    ChatgptLoginAccountResponse,
    GetAccountParams as V2GetAccountParams,
    GetAccountResponse,
    IdleThreadStatus,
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
from .models import (
    InitializeResponse,
    JsonObject,
    JsonValue,
    Notification,
    UnknownNotification,
)
from .retry import retry_on_overload

ModelT = TypeVar("ModelT", bound=BaseModel)
ApprovalHandler = Callable[[str, JsonObject | None], JsonObject]
RUNTIME_PKG_NAME = "openai-codex-cli-bin"
_GOAL_START_TIMEOUT_S = 30.0
_STDERR_TAIL_MAX_BYTES = 64 * 1024
_STDERR_READ_CHARS = 8 * 1024
_STDERR_DRAIN_JOIN_TIMEOUT_S = 1.0
_STDERR_TRUNCATION_MARKER = f"[stderr truncated; showing last {_STDERR_TAIL_MAX_BYTES} bytes]\n"
_CONTROL_METHODS = frozenset({"turn/interrupt", "turn/steer"})
_LOGGER = logging.getLogger(__name__)
# Display-only mirrors/progress. Never relax item, delta, usage, account,
# lifecycle, terminal or error validation: those carry authoritative evidence.
_RECOVERABLE_NOTIFICATION_METHODS = frozenset({
    "thread/started", "thread/status/changed", "turn/diff/updated",
    "turn/plan/updated", "item/mcpToolCall/progress",
})


@dataclass(slots=True)
class _Operation:
    deadline: float
    cancelled: threading.Event
    proc: subprocess.Popen[str] | None
    router: MessageRouter
    epoch: int = 0
    generation_bound: bool = False


@dataclass(slots=True)
class _Write:
    line: bytes
    deadline: float | None
    operation_cancelled: threading.Event
    done: threading.Event = field(default_factory=threading.Event)
    error: BaseException | None = None
    lock: LockType = field(default_factory=threading.Lock)
    started: bool = False
    cancelled: bool = False


@dataclass(slots=True)
class _ThreadStartLock:
    lock: LockType = field(default_factory=threading.Lock)
    users: int = 0


def _active_turn_id_from_error(exc: InvalidRequestError) -> str | None:
    match = re.search(r" but found `?([^`]+)`?$", exc.message)
    return match.group(1) if match is not None else None


def _params_dict(
    params: (
        V2ThreadStartParams
        | V2ThreadResumeParams
        | V2ThreadListParams
        | V2ThreadForkParams
        | V2TurnStartParams
        | V2GetAccountParams
        | V2LoginAccountParams
        | JsonObject
        | None
    ),
    *,
    exclude_fields: set[str] | None = None,
) -> JsonObject:
    if params is None:
        return {}
    if hasattr(params, "model_dump"):
        dumped = params.model_dump(
            by_alias=True,
            exclude_none=True,
            exclude=exclude_fields,
            mode="json",
        )
        if not isinstance(dumped, dict):
            raise TypeError("Expected model_dump() to return dict")
        # Only this nullable setting has preserve/clear semantics. Other None
        # defaults must remain omitted, including defaults supplied by wrappers.
        if "service_tier" in params.model_fields_set and params.service_tier is None:
            dumped["serviceTier"] = None
        return dumped
    if isinstance(params, dict):
        return params
    raise TypeError(f"Expected generated params model or dict, got {type(params).__name__}")


def _thread_identity_payload(
    thread_id: str, params: V2ThreadResumeParams | V2ThreadForkParams | JsonObject | None
) -> JsonObject:
    payload = _params_dict(params)
    if "threadId" in payload and payload["threadId"] != thread_id:
        raise ValueError("params.threadId does not match thread_id")
    return {**payload, "threadId": thread_id}


def _installed_codex_path() -> Path:
    try:
        from codex_cli_bin import bundled_codex_path
    except ImportError as exc:
        raise FileNotFoundError(
            "Unable to locate the pinned Codex runtime. Install the published SDK build "
            f"with its {RUNTIME_PKG_NAME} dependency, or set CodexConfig.codex_bin "
            "explicitly."
        ) from exc

    return bundled_codex_path()


def _installed_codex_path_dirs() -> tuple[Path, ...]:
    from codex_cli_bin import bundled_path_dir

    path_dir = bundled_path_dir()
    return (path_dir,) if path_dir is not None else ()


def _prepend_path_dirs(env: dict[str, str], path_dirs: tuple[Path, ...]) -> None:
    if not path_dirs:
        return

    path_key = _path_env_key(env)
    for key in list(env):
        if key.upper() == "PATH" and key != path_key:
            env.pop(key)

    path_sep = os.pathsep
    existing_path = env.get(path_key, "")
    path_dir_values = [str(path_dir) for path_dir in path_dirs]
    existing_entries = [
        entry for entry in existing_path.split(path_sep) if entry and entry not in path_dir_values
    ]
    env[path_key] = path_sep.join([*path_dir_values, *existing_entries])


def _path_env_key(env: dict[str, str]) -> str:
    matching_keys = [key for key in env if key.upper() == "PATH"]
    if "Path" in matching_keys:
        return "Path"
    return matching_keys[-1] if matching_keys else "PATH"


@dataclass(frozen=True)
class CodexBinResolverOps:
    installed_codex_path: Callable[[], Path]
    path_exists: Callable[[Path], bool]


def _default_codex_bin_resolver_ops() -> CodexBinResolverOps:
    return CodexBinResolverOps(
        installed_codex_path=_installed_codex_path,
        path_exists=lambda path: path.exists(),
    )


def resolve_codex_bin(config: "CodexConfig", ops: CodexBinResolverOps) -> Path:
    if config.codex_bin is not None:
        codex_bin = Path(config.codex_bin)
        if not ops.path_exists(codex_bin):
            raise FileNotFoundError(
                f"Codex binary not found at {codex_bin}. Set CodexConfig.codex_bin "
                "to a valid binary path."
            )
        return codex_bin

    return ops.installed_codex_path()


def _resolve_codex_bin(config: "CodexConfig") -> Path:
    return resolve_codex_bin(config, _default_codex_bin_resolver_ops())


@dataclass(slots=True)
class CodexConfig:
    """Configuration for launching and identifying the local Codex runtime.

    Most callers can use ``Codex()`` without configuration. Set ``codex_bin``
    only when intentionally using a specific local Codex executable.
    """

    codex_bin: str | None = None
    launch_args_override: tuple[str, ...] | None = None
    config_overrides: tuple[str, ...] = ()
    cwd: str | None = None
    env: dict[str, str] | None = None
    client_name: str = "codex_python_sdk"
    client_title: str = "Codex Python SDK"
    client_version: str = SDK_VERSION
    experimental_api: bool = True
    operation_timeout_s: float = 300.0
    shutdown_timeout_s: float = 2.0
    max_message_bytes: int = 8 * 1024 * 1024
    max_buffered_notifications: int = 4096
    max_buffer_bytes: int = 64 * 1024 * 1024
    max_notification_routes: int = 256
    max_in_flight_requests: int = 32
    max_control_requests: int = 2
    notification_timeout_s: float = 300.0
    turn_timeout_s: float | None = None

    def __post_init__(self) -> None:
        for name in (
            "operation_timeout_s", "shutdown_timeout_s", "notification_timeout_s", "turn_timeout_s"
        ):
            value = getattr(self, name)
            if name == "turn_timeout_s" and value is None:
                continue
            if (
                not isinstance(value, (int, float))
                or isinstance(value, bool)
                or not 0 < value <= threading.TIMEOUT_MAX
            ):
                raise ValueError(f"{name} must be finite and > 0, at most {threading.TIMEOUT_MAX}")
        for name in (
            "max_message_bytes",
            "max_buffered_notifications",
            "max_buffer_bytes",
            "max_notification_routes",
            "max_in_flight_requests",
            "max_control_requests",
        ):
            value = getattr(self, name)
            if not isinstance(value, int) or isinstance(value, bool) or value < 1:
                raise ValueError(f"{name} must be a positive integer")


class CodexClient:
    """Synchronous typed JSON-RPC client for `codex app-server` over stdio."""

    def __init__(
        self,
        config: CodexConfig | None = None,
        approval_handler: ApprovalHandler | None = None,
    ) -> None:
        self.config = config or CodexConfig()
        self._approval_handler = approval_handler or self._default_approval_handler
        # Permits survive transport restart and are released only when the real
        # callback returns. A blocked old callback cannot mint replacement workers.
        self._server_request_slots = threading.BoundedSemaphore(4)
        self._proc: subprocess.Popen[str] | None = None
        self._process_epoch = 0
        self._lifecycle_lock = threading.Lock()
        self._thread_start_locks_guard = threading.Lock()
        self._thread_start_locks: dict[str, _ThreadStartLock] = {}
        self._router = self._new_router()
        self._operation_local = threading.local()
        self._operation_slots = threading.BoundedSemaphore(self.config.max_in_flight_requests)
        self._control_slots = threading.BoundedSemaphore(self.config.max_control_requests)
        self._closing = False
        self._stopped = threading.Event()
        self._writes: queue.Queue[_Write | None] = queue.Queue(
            self.config.max_in_flight_requests + self.config.max_control_requests + 5
        )
        self._writer_thread: threading.Thread | None = None
        self._stderr_lock = threading.Lock()
        self._stderr_tail_bytes = bytearray()
        self._stderr_truncated = False
        self._stderr_thread: threading.Thread | None = None
        self._reader_thread: threading.Thread | None = None
        self._exit_thread: threading.Thread | None = None

    def _new_router(self) -> MessageRouter:
        return MessageRouter(
            max_notifications=self.config.max_buffered_notifications,
            max_buffer_bytes=self.config.max_buffer_bytes,
            max_routes=self.config.max_notification_routes,
            max_requests=self.config.max_in_flight_requests,
            max_control_requests=self.config.max_control_requests,
            operation_timeout_s=self.config.operation_timeout_s,
            notification_timeout_s=self.config.notification_timeout_s,
            turn_timeout_s=self.config.turn_timeout_s,
        )

    @contextmanager
    def _operation(
        self, cancelled: threading.Event | None = None, *, control: bool = False,
        rpc_control: bool = False, expected_epoch: int | None = None,
        deadline: float | None = None,
    ) -> Iterator[_Operation]:
        current = getattr(self._operation_local, "current", None)
        if current is not None:
            if expected_epoch is not None and current.epoch != expected_epoch:
                raise TransportClosedError("turn handle belongs to a closed Codex process")
            yield current
            return
        slots = self._control_slots if rpc_control else self._operation_slots
        if not control and not slots.acquire(blocking=False):
            raise CodexError("in-flight operation limit exceeded")
        try:
            with self._lifecycle_lock:
                if expected_epoch is not None and (
                    self._proc is None or self._closing or self._process_epoch != expected_epoch
                ):
                    raise TransportClosedError("turn handle belongs to a closed Codex process")
                operation = _Operation(
                    time.monotonic() + self.config.operation_timeout_s if deadline is None else deadline,
                    cancelled if cancelled is not None else threading.Event(),
                    self._proc,
                    self._router,
                    self._process_epoch,
                    generation_bound=expected_epoch is not None,
                )
            self._operation_local.current = operation
            try:
                yield operation
            finally:
                del self._operation_local.current
        finally:
            if not control:
                slots.release()

    @contextmanager
    def _cleanup_operation(self, origin: _Operation) -> Iterator[None]:
        # Cleanup gets a fresh deadline, but never a replacement transport.
        self._operation_local.current = _Operation(
            time.monotonic() + self.config.operation_timeout_s,
            threading.Event(),
            origin.proc,
            origin.router,
            origin.epoch,
            generation_bound=True,
        )
        try:
            yield
        finally:
            del self._operation_local.current

    def _check_operation(self, operation: _Operation) -> float:
        remaining = operation.deadline - time.monotonic()
        error: BaseException | None = None
        if operation.cancelled.is_set():
            error = TransportClosedError("operation cancelled")
        elif remaining <= 0:
            error = TimeoutError("operation deadline exceeded")
        if error is not None:
            raise error
        return min(remaining, 0.05)

    def _abort_transport(
        self, proc: subprocess.Popen[str], router: MessageRouter, error: BaseException
    ) -> None:
        # Never wait for a pipe owner or acquire its I/O lock here.
        router.fail_all(error)
        with self._lifecycle_lock:
            if proc is self._proc:
                self._stopped.set()
        try:
            proc.terminate()
        except OSError:
            pass

    def __enter__(self) -> "CodexClient":
        self.start()
        return self

    def __exit__(self, _exc_type, _exc, _tb) -> None:
        self.close()

    def start(self) -> None:
        self._start_process()

    def _start_process(self) -> bool:
        """Start the process and indicate whether this caller created it."""
        with self._lifecycle_lock:
            operation = getattr(self._operation_local, "current", None)
            if operation is not None:
                self._check_operation(operation)
                if operation.generation_bound and operation.proc is not self._proc:
                    raise TransportClosedError("operation belongs to a previous transport")
            if self._closing:
                raise TransportClosedError("Codex process is closing")
            if self._proc is not None:
                if self._stopped.is_set():
                    raise TransportClosedError("failed transport must be closed before restart")
                return False
            if any(
                thread is not None and thread.is_alive()
                for thread in (
                    self._reader_thread,
                    self._stderr_thread,
                    self._writer_thread,
                    self._exit_thread,
                )
            ):
                raise TransportClosedError("previous transport workers have not stopped")

            path_dirs: tuple[Path, ...] = ()
            if self.config.launch_args_override is not None:
                args = list(self.config.launch_args_override)
            else:
                codex_bin = _resolve_codex_bin(self.config)
                if self.config.codex_bin is None:
                    path_dirs = _installed_codex_path_dirs()
                args = [str(codex_bin)]
                for kv in self.config.config_overrides:
                    args.extend(["--config", kv])
                args.extend(["app-server", "--listen", "stdio://"])

            env = os.environ.copy()
            if self.config.env:
                env.update(self.config.env)
            _prepend_path_dirs(env, path_dirs)

            proc = subprocess.Popen(
                args,
                stdin=subprocess.PIPE,
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
                text=True,
                encoding="utf-8",
                errors="replace",
                cwd=self.config.cwd,
                env=env,
                bufsize=1,
            )
            router = self._new_router()
            self._router = router
            with self._stderr_lock:
                self._stderr_tail_bytes.clear()
                self._stderr_truncated = False
            self._proc = proc
            self._process_epoch += 1
            self._stopped = threading.Event()
            # Ordinary RPCs, reserved controls, four callbacks and a reader reply.
            self._writes = queue.Queue(
                self.config.max_in_flight_requests + self.config.max_control_requests + 5
            )
            self._writer_thread = threading.Thread(
                target=self._writer_loop,
                args=(proc, router, self._writes, self._stopped),
                name="codex-stdin",
                daemon=True,
            )
            self._writer_thread.start()
            if operation is not None:
                operation.proc, operation.router = proc, router
                operation.epoch = self._process_epoch
            self._start_stderr_drain_thread(proc)
            delivery_lock = threading.Lock()
            self._start_reader_thread(proc, router, delivery_lock)
            self._start_exit_observer(proc, router, self._reader_thread, delivery_lock)
            return True

    def close(self) -> None:
        with self._lifecycle_lock:
            operation = getattr(self._operation_local, "current", None)
            if (
                operation is not None
                and operation.generation_bound
                and (operation.proc is not self._proc or operation.epoch != self._process_epoch)
            ):
                return
            if self._proc is None or self._closing:
                return
            self._closing = True
            proc, router = self._proc, self._router
            stopped, writes = self._stopped, self._writes
            threads = (
                self._writer_thread,
                self._stderr_thread,
                self._reader_thread,
                self._exit_thread,
            )
        deadline = time.monotonic() + self.config.shutdown_timeout_s
        try:
            # Signal before waking a writer that will close/flush stdin on exit.
            # Neither termination nor joining the pipe owner requires its lock.
            try:
                proc.terminate()
            except OSError:
                try:
                    proc.kill()
                except OSError:
                    pass
            stopped.set()
            router.fail_all(
                TransportClosedError("Codex process was closed"), discard_completed=True
            )
            while True:
                try:
                    pending = writes.get_nowait()
                except queue.Empty:
                    break
                if pending is not None:
                    pending.error = TransportClosedError("Codex process was closed")
                    pending.done.set()
            writes.put_nowait(None)
            try:
                proc.wait(timeout=max(0.0, (deadline - time.monotonic()) / 2))
            except (OSError, subprocess.TimeoutExpired):
                try:
                    proc.kill()
                except OSError:
                    pass
                try:
                    proc.wait(timeout=max(0.0, deadline - time.monotonic()))
                except subprocess.TimeoutExpired:
                    pass
            for thread in threads:
                if thread is not None and thread is not threading.current_thread():
                    thread.join(timeout=max(0.0, deadline - time.monotonic()))
        finally:
            with self._lifecycle_lock:
                # Keep an unreaped process reachable, and prohibit restart while
                # old pipe owners remain alive (including inherited pipe handles).
                if proc.poll() is not None:
                    self._proc = None
                self._closing = False

    def initialize(self, *, notification_opt_outs: tuple[str, ...] = ()) -> InitializeResponse:
        with self._operation():
            result = self.request(
                "initialize",
                {
                    "clientInfo": {
                        "name": self.config.client_name,
                        "title": self.config.client_title,
                        "version": self.config.client_version,
                    },
                    "capabilities": {
                        "experimentalApi": self.config.experimental_api,
                        **(
                            {"optOutNotificationMethods": list(notification_opt_outs)}
                            if notification_opt_outs
                            else {}
                        ),
                    },
                },
                response_model=InitializeResponse,
            )
            self.notify("initialized", None)
            return result

    @property
    def process_epoch(self) -> int:
        """Return the transport generation used to reject stale handles."""
        return self._process_epoch

    def request(
        self,
        method: str,
        params: JsonObject | None,
        *,
        response_model: type[ModelT],
    ) -> ModelT:
        try:
            result = self._request_raw(method, params)
        except MethodNotFoundError as exc:
            if method.startswith("thread/goal/"):
                raise MethodNotFoundError(exc.code, "This runtime has retired thread goals. Use thread/turn operations; historical goal methods require an older compatible runtime.", exc.data) from exc
            if method.startswith("externalAgentConfig/"):
                raise MethodNotFoundError(exc.code, "This runtime does not support the legacy external-agent import API. Import with a compatible runtime version; no migration was performed.", exc.data) from exc
            raise
        if not isinstance(result, dict):
            raise CodexError(f"{method} response must be a JSON object")
        return response_model.model_validate(result)

    def _request_raw(self, method: str, params: JsonObject | None = None) -> JsonValue:
        """Send one bounded JSON-RPC operation through this transport generation."""
        with self._operation(rpc_control=method in _CONTROL_METHODS) as operation:
            with self._lifecycle_lock:
                proc, router = self._proc, self._router
                if proc is None or self._closing:
                    raise TransportClosedError("Codex process is not running")
                if (
                    operation.proc is not None or operation.generation_bound
                ) and operation.proc is not proc:
                    raise TransportClosedError("operation belongs to a previous transport")
                operation.proc, operation.router = proc, router
                request_id = str(uuid.uuid4())
                waiter = router.create_response_waiter(
                    request_id, control=method in _CONTROL_METHODS
                )
            try:
                message: JsonObject = {"id": request_id, "method": method}
                if params is not None:
                    message["params"] = params
                self._write_message(message, proc=proc)
                while True:
                    if method == "turn/start" and operation.cancelled.is_set():
                        # The bounded async worker retains ownership until the
                        # start result can be interrupted by its on_cancel hook.
                        remaining = operation.deadline - time.monotonic()
                        if remaining <= 0:
                            raise TimeoutError("turn/start response deadline exceeded")
                        timeout = min(remaining, 0.05)
                    else:
                        timeout = self._check_operation(operation)
                    try:
                        item = waiter.get(timeout=timeout)
                        break
                    except queue.Empty:
                        continue
                if isinstance(item, BaseException):
                    raise item
                return item
            finally:
                router.discard_response_waiter(request_id)

    def notify(self, method: str, params: JsonObject | None = None) -> None:
        """Send a JSON-RPC notification without waiting for a response."""
        message: JsonObject = {"method": method}
        if params is not None:
            message["params"] = params
        self._write_message(message)

    def next_notification(self, timeout_s: float | None = None) -> Notification:
        """Return the next notification that is not scoped to an active turn."""
        return self._router.next_global_notification(timeout_s)

    def register_login_notifications(self, login_id: str) -> None:
        """Start routing notifications for one interactive login attempt."""
        operation = getattr(self._operation_local, "current", None)
        router = operation.router if operation is not None else self._router
        router.register_login(login_id, deadline=operation.deadline if operation else None)

    def unregister_login_notifications(self, login_id: str) -> None:
        """Stop routing notifications for one interactive login attempt."""
        operation = getattr(self._operation_local, "current", None)
        (operation.router if operation is not None else self._router).unregister_login(login_id)

    def next_login_notification(
        self, login_id: str, timeout_s: float | None = None
    ) -> Notification:
        """Return the next routed notification for the requested login id."""
        return self._router.next_login_notification(login_id, timeout_s)

    def register_turn_notifications(self, turn_id: str) -> None:
        """Start routing notifications for one turn into its dedicated queue."""
        operation = getattr(self._operation_local, "current", None)
        router = operation.router if operation is not None else self._router
        router.register_turn(turn_id)

    def unregister_turn_notifications(self, turn_id: str) -> None:
        """Stop routing notifications for one turn into its dedicated queue."""
        operation = getattr(self._operation_local, "current", None)
        (operation.router if operation is not None else self._router).unregister_turn(turn_id)

    def next_turn_notification(self, turn_id: str, timeout_s: float | None = None) -> Notification:
        """Return the next routed notification for the requested turn id."""
        return self._router.next_turn_notification(turn_id, timeout_s)

    def register_goal_operation(self, thread_id: str) -> _GoalOperationState:
        """Register a private thread-scoped route for a logical goal turn."""
        operation = getattr(self._operation_local, "current", None)
        router = operation.router if operation is not None else self._router
        return router.register_goal(thread_id, deadline=operation.deadline if operation else None)

    def reserve_goal_operation(self, thread_id: str) -> _GoalOperationState:
        """Reserve a private thread route before replacing its stored goal."""
        operation = getattr(self._operation_local, "current", None)
        router = operation.router if operation is not None else self._router
        return router.reserve_goal(thread_id, deadline=operation.deadline if operation else None)

    def unregister_goal_operation(self, state: _GoalOperationState) -> None:
        """Release routing state for one logical goal turn."""
        operation = getattr(self._operation_local, "current", None)
        (operation.router if operation is not None else self._router).unregister_goal(state)

    def next_goal_notification(
        self, state: _GoalOperationState, timeout_s: float | None = None
    ) -> Notification:
        """Wait for the next notification in a logical goal turn."""
        return state.next_notification(timeout_s)

    def account_login_start(
        self,
        params: V2LoginAccountParams | JsonObject,
    ) -> LoginAccountResponse:
        with self._operation() as operation:
            router = self._bind_start_transport(operation)
            payload = _params_dict(params)
            reservation = (router.reserve_start("login")
                           if payload.get("type") in ("chatgpt", "chatgptDeviceCode") else None)
            router.begin_login_start()
            try:
                response = self.request(
                    "account/login/start",
                    payload,
                    response_model=LoginAccountResponse,
                )
                response_root = response.root
                if isinstance(
                    response_root,
                    ChatgptLoginAccountResponse | ChatgptDeviceCodeLoginAccountResponse,
                ):
                    router.register_login(
                        response_root.login_id, deadline=operation.deadline, reservation=reservation,
                    )
                return response
            finally:
                if reservation is not None:
                    router.release_start(reservation)
                router.end_login_start()

    def account_login_cancel(self, login_id: str) -> CancelLoginAccountResponse:
        with self._operation() as operation:
            router = operation.router
            response = self.request(
                "account/login/cancel",
                {"loginId": login_id},
                response_model=CancelLoginAccountResponse,
            )
            if response.status.value == "canceled":
                router.retire_login(login_id)
            return response

    def account_read(
        self,
        params: V2GetAccountParams | JsonObject | None = None,
    ) -> GetAccountResponse:
        return self.request(
            "account/read",
            _params_dict(params),
            response_model=GetAccountResponse,
        )

    def account_logout(self) -> LogoutAccountResponse:
        return self.request("account/logout", None, response_model=LogoutAccountResponse)

    def thread_start(
        self, params: V2ThreadStartParams | JsonObject | None = None
    ) -> ThreadStartResponse:
        return self.request(
            "thread/start", _params_dict(params), response_model=ThreadStartResponse
        )

    def thread_resume(
        self,
        thread_id: str,
        params: V2ThreadResumeParams | JsonObject | None = None,
    ) -> ThreadResumeResponse:
        payload = _thread_identity_payload(thread_id, params)
        return self.request("thread/resume", payload, response_model=ThreadResumeResponse)

    def thread_list(
        self, params: V2ThreadListParams | JsonObject | None = None
    ) -> ThreadListResponse:
        return self.request("thread/list", _params_dict(params), response_model=ThreadListResponse)

    def thread_read(self, thread_id: str, include_turns: bool = False) -> ThreadReadResponse:
        return self.request(
            "thread/read",
            {"threadId": thread_id, "includeTurns": include_turns},
            response_model=ThreadReadResponse,
        )

    def thread_fork(
        self,
        thread_id: str,
        params: V2ThreadForkParams | JsonObject | None = None,
    ) -> ThreadForkResponse:
        payload = _thread_identity_payload(thread_id, params)
        return self.request("thread/fork", payload, response_model=ThreadForkResponse)

    def thread_archive(self, thread_id: str) -> ThreadArchiveResponse:
        return self.request(
            "thread/archive",
            {"threadId": thread_id},
            response_model=ThreadArchiveResponse,
        )

    def thread_unarchive(self, thread_id: str) -> ThreadUnarchiveResponse:
        return self.request(
            "thread/unarchive",
            {"threadId": thread_id},
            response_model=ThreadUnarchiveResponse,
        )

    def thread_set_name(self, thread_id: str, name: str) -> ThreadSetNameResponse:
        return self.request(
            "thread/name/set",
            {"threadId": thread_id, "name": name},
            response_model=ThreadSetNameResponse,
        )

    def thread_compact(self, thread_id: str) -> ThreadCompactStartResponse:
        return self.request(
            "thread/compact/start",
            {"threadId": thread_id},
            response_model=ThreadCompactStartResponse,
        )

    def thread_goal_clear(self, thread_id: str) -> ThreadGoalClearResponse:
        """Clear the persisted goal for a thread before replacing it."""
        return self.request(
            "thread/goal/clear",
            {"threadId": thread_id},
            response_model=ThreadGoalClearResponse,
        )

    def thread_goal_set(
        self,
        thread_id: str,
        *,
        objective: str | None = None,
        status: ThreadGoalStatus | None = None,
    ) -> ThreadGoalSetResponse:
        """Create or update the persisted goal for a thread."""
        payload: JsonObject = {"threadId": thread_id}
        if objective is not None:
            payload["objective"] = objective
        if status is not None:
            payload["status"] = status.value
        return self.request(
            "thread/goal/set",
            payload,
            response_model=ThreadGoalSetResponse,
        )

    def pause_goal(self, thread_id: str) -> ThreadGoalSetResponse:
        """Pause the active goal used by a logical goal turn."""
        return self.thread_goal_set(thread_id, status=ThreadGoalStatus.paused)

    def cancel_goal_operation(self, state: _GoalOperationState) -> None:
        """Best-effort cleanup after a logical goal operation is cancelled."""
        try:
            self.pause_goal(state.thread_id)
        except Exception:
            pass
        self._interrupt_goal_operation(state)

    def _interrupt_goal_operation(self, state: _GoalOperationState) -> None:
        turn_id = state.turn_for_interrupt()
        if turn_id is None:
            return
        try:
            self.turn_interrupt(state.thread_id, turn_id)
        except InvalidRequestError as exc:
            if not exc.message.startswith("expected active turn id"):
                return
            next_turn_id = _active_turn_id_from_error(exc) or state.current_turn()
            if next_turn_id is None or next_turn_id == turn_id:
                return
            try:
                self.turn_interrupt(state.thread_id, next_turn_id)
            except Exception:
                pass
        except Exception:
            pass

    def start_goal_operation(
        self,
        thread_id: str,
        objective: str,
    ) -> tuple[_GoalOperationState, str]:
        """Start a logical goal and wait for its runtime-generated first turn."""
        with self._thread_start_lock(thread_id):
            return self._start_goal_operation(thread_id, objective)

    def _start_goal_operation(
        self,
        thread_id: str,
        objective: str,
    ) -> tuple[_GoalOperationState, str]:
        thread = self.thread_read(thread_id).thread
        if not isinstance(thread.status.root, IdleThreadStatus):
            raise InvalidRequestError(
                -32600,
                f"thread must be idle before starting a goal: {thread_id}",
            )
        if thread.ephemeral or thread.path is None:
            raise InvalidRequestError(
                -32600,
                f"thread must be persisted before starting a goal: {thread_id}",
            )

        state = self.reserve_goal_operation(thread_id)
        activated = False
        try:
            self.thread_goal_clear(thread_id)
            state.activate_turn_routing()
            self.thread_goal_set(
                thread_id,
                objective=objective,
                status=ThreadGoalStatus.active,
            )
            activated = True
            deadline = time.monotonic() + _GOAL_START_TIMEOUT_S
            operation = self._operation_local.current
            turn_id = None
            while turn_id is None and time.monotonic() < deadline:
                timeout = min(self._check_operation(operation), deadline - time.monotonic())
                turn_id = state.wait_for_start(max(0.0, timeout))
            if turn_id is None:
                raise TimeoutError(
                    "timed out waiting for goal turn to start after "
                    f"{int(_GOAL_START_TIMEOUT_S)} seconds"
                )
            return state, turn_id
        except BaseException as exc:
            if activated or not isinstance(exc, (InvalidRequestError, MethodNotFoundError)):
                self.cancel_goal_operation(state)
            state.finish()
            self.unregister_goal_operation(state)
            raise

    def turn_start(
        self,
        thread_id: str,
        input_items: list[JsonObject] | JsonObject | str,
        params: V2TurnStartParams | JsonObject | None = None,
    ) -> TurnStartResponse:
        """Start a turn and register its notification queue as early as possible."""
        started, _ = self._turn_start_owned(thread_id, input_items, params)
        return started

    def _bind_start_transport(self, operation: _Operation) -> MessageRouter:
        with self._lifecycle_lock:
            if self._closing or self._proc is None:
                raise TransportClosedError("Codex process is not running")
            if operation.proc is not self._proc or operation.epoch != self._process_epoch:
                raise TransportClosedError("operation belongs to a previous transport")
            operation.generation_bound = True
            return operation.router

    def _turn_start_owned(
        self,
        thread_id: str,
        input_items: list[JsonObject] | JsonObject | str,
        params: V2TurnStartParams | JsonObject | None = None,
    ) -> tuple[TurnStartResponse, _Operation]:
        with self._thread_start_lock(thread_id):
            operation = self._operation_local.current
            router = self._bind_start_transport(operation)
            if router.has_goal(thread_id):
                raise InvalidRequestError(
                    -32600,
                    f"thread has an active goal operation: {thread_id}",
                )
            payload = {
                **_params_dict(params, exclude_fields={"input", "thread_id"}),
                "threadId": thread_id,
                "input": self._normalize_input_items(input_items),
            }
            reservation = router.reserve_start("turn")
            try:
                started = self.request("turn/start", payload, response_model=TurnStartResponse)
                router.register_turn(started.turn.id, reservation=reservation)
                return started, operation
            finally:
                router.release_start(reservation)

    @contextmanager
    def _thread_start_lock(self, thread_id: str) -> Iterator[None]:
        with self._operation() as operation:
            with self._thread_start_lock_inner(thread_id, operation):
                yield

    @contextmanager
    def _thread_start_lock_inner(self, thread_id: str, operation: _Operation) -> Iterator[None]:
        with self._thread_start_locks_guard:
            entry = self._thread_start_locks.get(thread_id)
            if entry is None:
                entry = _ThreadStartLock()
                self._thread_start_locks[thread_id] = entry
            entry.users += 1
        try:
            while not entry.lock.acquire(timeout=self._check_operation(operation)):
                pass
            try:
                yield
            finally:
                entry.lock.release()
        finally:
            with self._thread_start_locks_guard:
                entry.users -= 1
                if entry.users == 0:
                    self._thread_start_locks.pop(thread_id, None)

    def turn_interrupt(self, thread_id: str, turn_id: str) -> TurnInterruptResponse:
        return self.request(
            "turn/interrupt",
            {"threadId": thread_id, "turnId": turn_id},
            response_model=TurnInterruptResponse,
        )

    def turn_steer(
        self,
        thread_id: str,
        expected_turn_id: str,
        input_items: list[JsonObject] | JsonObject | str,
        *,
        client_user_message_id: str | None = None,
    ) -> TurnSteerResponse:
        payload: JsonObject = {
            "threadId": thread_id,
            "expectedTurnId": expected_turn_id,
            "input": self._normalize_input_items(input_items),
        }
        if client_user_message_id is not None:
            payload["clientUserMessageId"] = client_user_message_id
        return self.request(
            "turn/steer",
            payload,
            response_model=TurnSteerResponse,
        )

    def model_list(self, include_hidden: bool = False) -> ModelListResponse:
        with self._operation():
            params: JsonObject = {"includeHidden": include_hidden}
            response = self.request("model/list", params, response_model=ModelListResponse)
            if response.next_cursor is None:
                return response

            data = list(response.data)
            cursor = response.next_cursor
            seen: set[str] = set()
            while cursor is not None:
                if cursor in seen:
                    raise CodexError("model/list returned a repeated pagination cursor")
                seen.add(cursor)
                params["cursor"] = cursor
                page = self.request("model/list", params, response_model=ModelListResponse)
                data.extend(page.data)
                cursor = page.next_cursor
            return response.model_copy(update={"data": data, "next_cursor": None})

    def request_with_retry_on_overload(
        self,
        method: str,
        params: JsonObject | None,
        *,
        response_model: type[ModelT],
        max_attempts: int = 3,
        initial_delay_s: float = 0.25,
        max_delay_s: float = 2.0,
    ) -> ModelT:
        with self._operation(rpc_control=method in _CONTROL_METHODS) as operation:
            return retry_on_overload(
                lambda: self.request(method, params, response_model=response_model),
                max_attempts=max_attempts,
                initial_delay_s=initial_delay_s,
                max_delay_s=max_delay_s,
                timeout_s=max(0.0, operation.deadline - time.monotonic()),
                _cancelled=operation.cancelled,
            )

    def wait_for_turn_completed(self, turn_id: str) -> TurnCompletedNotification:
        """Block on the routed turn stream until the matching completion arrives."""
        operation = getattr(self._operation_local, "current", None)
        router = operation.router if operation is not None else self._router
        router.register_turn(turn_id)
        try:
            while True:
                notification = router.next_turn_notification(turn_id)
                if (
                    notification.method == "turn/completed"
                    and isinstance(notification.payload, TurnCompletedNotification)
                    and notification.payload.turn.id == turn_id
                ):
                    return notification.payload
        finally:
            router.unregister_turn(turn_id)

    def wait_for_login_completed(
        self,
        login_id: str,
    ) -> AccountLoginCompletedNotification:
        """Block until the matching interactive login attempt completes."""
        router = self._router
        router.register_login(login_id)
        try:
            while True:
                notification = router.next_login_notification(login_id)
                if (
                    notification.method == "account/login/completed"
                    and isinstance(notification.payload, AccountLoginCompletedNotification)
                    and notification.payload.login_id == login_id
                ):
                    return notification.payload
        finally:
            router.unregister_login(login_id)

    def stream_text(
        self,
        thread_id: str,
        text: str,
        params: V2TurnStartParams | JsonObject | None = None,
        *,
        cancel_on_close: bool = False,
    ) -> Iterator[AgentMessageDeltaNotification]:
        """Yield text deltas; failed turns raise, interrupted turns end normally."""
        started, origin = self._turn_start_owned(thread_id, text, params=params)
        turn_id = started.turn.id
        completed = False
        try:
            while True:
                notification = origin.router.next_turn_notification(turn_id)
                if (
                    notification.method == "item/agentMessage/delta"
                    and isinstance(notification.payload, AgentMessageDeltaNotification)
                    and notification.payload.turn_id == turn_id
                ):
                    yield notification.payload
                    continue
                if (
                    notification.method == "turn/completed"
                    and isinstance(notification.payload, TurnCompletedNotification)
                    and notification.payload.turn.id == turn_id
                ):
                    completed = True
                    _raise_for_failed_turn(notification.payload.turn)
                    break
        finally:
            try:
                if cancel_on_close and not completed:
                    with self._operation(rpc_control=True, expected_epoch=origin.epoch):
                        self.turn_interrupt(thread_id, turn_id)
            finally:
                origin.router.unregister_turn(turn_id)

    def _coerce_notification(self, method: str, params: object) -> Notification:
        params_dict = params if isinstance(params, dict) else {}

        model = NOTIFICATION_MODELS.get(method)
        if model is None:
            return Notification(method=method, payload=UnknownNotification(params=params_dict))

        try:
            payload = model.model_validate(params_dict)
        except Exception as exc:  # noqa: BLE001
            if method in _RECOVERABLE_NOTIFICATION_METHODS and isinstance(params, dict):
                try:
                    _LOGGER.warning(
                        "Invalid nonessential notification %r; retained as raw payload", method
                    )
                except Exception:
                    pass  # A caller's logging handler must not break the reader.
                return Notification(method=method, payload=UnknownNotification(params=params_dict))
            raise CodexError(f"Invalid payload for known notification {method!r}") from exc
        return Notification(method=method, payload=payload)

    def _normalize_input_items(
        self,
        input_items: list[JsonObject] | JsonObject | str,
    ) -> list[JsonObject]:
        if isinstance(input_items, str):
            return [{"type": "text", "text": input_items}]
        if isinstance(input_items, dict):
            return [input_items]
        return input_items

    def _default_approval_handler(self, method: str, params: JsonObject | None) -> JsonObject:
        """Fail closed unless the caller explicitly installs an approval handler."""
        if method == "item/commandExecution/requestApproval":
            return {"decision": "decline"}
        if method == "item/fileChange/requestApproval":
            return {"decision": "decline"}
        if method == "item/permissions/requestApproval":
            return {"permissions": {}, "scope": "turn"}
        raise CodexError(f"Unsupported server request: {method}")

    def _start_stderr_drain_thread(self, proc: subprocess.Popen[str]) -> None:
        if proc.stderr is None:
            return
        stderr = proc.stderr

        def _drain() -> None:
            try:
                while chunk := stderr.read(_STDERR_READ_CHARS):
                    self._append_stderr(chunk)
            finally:
                stderr.close()

        self._stderr_thread = threading.Thread(target=_drain, daemon=True)
        self._stderr_thread.start()

    def _start_reader_thread(
        self, proc: subprocess.Popen[str], router: MessageRouter, delivery_lock: LockType
    ) -> None:
        """Start the sole stdout reader that fans messages into router queues."""
        if proc.stdout is None:
            return

        self._reader_thread = threading.Thread(
            target=self._reader_loop, args=(proc, router, delivery_lock), daemon=True
        )
        self._reader_thread.start()

    def _start_exit_observer(
        self,
        proc: subprocess.Popen[str],
        router: MessageRouter,
        reader: threading.Thread | None,
        delivery_lock: LockType,
    ) -> None:
        """Observe root exit independently of descendant-held buffered pipes.

        Old I/O workers remain owned and prevent restart until they settle. Never
        close a buffered pipe concurrently with its reader under the lifecycle lock.
        """

        def observe() -> None:
            try:
                code = proc.wait()
                if reader is not None:
                    reader.join(timeout=0.1)
                # A slow decode/coercion is not a descendant-held pipe. Let the
                # frame currently being delivered reach terminal retention
                # before publishing sticky transport failure. Blocking readline
                # never owns this lock; explicit close also remains independent.
                with delivery_lock:
                    with self._lifecycle_lock:
                        if proc is not self._proc or router is not self._router or self._closing:
                            return
                        self._stopped.set()
                    incomplete = reader is not None and reader.is_alive()
                    suffix = (
                        "; trailing output capture is incomplete; reader cleanup remains owned"
                        if incomplete
                        else ""
                    )
                    router.fail_all(
                        TransportClosedError(f"Codex process exited with code {code}{suffix}")
                    )
            except OSError as error:
                with delivery_lock:
                    router.fail_all(
                        TransportClosedError(f"Codex process exit observation failed: {error}")
                    )

        self._exit_thread = threading.Thread(target=observe, name="codex-exit", daemon=True)
        self._exit_thread.start()

    def _reader_loop(
        self,
        proc: subprocess.Popen[str] | None = None,
        router: MessageRouter | None = None,
        delivery_lock: LockType | None = None,
    ) -> None:
        """Continuously classify transport messages into requests, responses, and events."""
        active_router = router or self._router

        def dispatch(msg: dict[str, JsonValue]) -> None:
            if "method" in msg:
                if "id" not in msg:
                    method = msg["method"]
                    if isinstance(method, str):
                        active_router.route_notification(
                            self._coerce_notification(method, msg.get("params"))
                        )
            else:
                active_router.route_response(msg)

        try:
            while True:
                msg = self._read_message(proc, dispatch=dispatch, delivery_lock=delivery_lock)
                if "method" in msg and "id" in msg:
                    # Capacity-exhaustion replies can wait on stdin. Neither
                    # those writes nor application callbacks own the frame fence.
                    self._dispatch_server_request(msg, proc, active_router)
        except BaseException as exc:
            active_router.fail_all(exc)
            if proc is not None:
                self._abort_transport(proc, active_router, exc)
        finally:
            if proc is not None and proc.stdout is not None:
                proc.stdout.close()

    def _append_stderr(self, chunk: str) -> None:
        encoded = chunk.encode("utf-8")
        if not encoded:
            return

        with self._stderr_lock:
            if len(encoded) >= _STDERR_TAIL_MAX_BYTES:
                self._stderr_truncated = (
                    self._stderr_truncated
                    or bool(self._stderr_tail_bytes)
                    or len(encoded) > _STDERR_TAIL_MAX_BYTES
                )
                self._stderr_tail_bytes = bytearray(encoded[-_STDERR_TAIL_MAX_BYTES:])
                return

            overflow = len(self._stderr_tail_bytes) + len(encoded) - _STDERR_TAIL_MAX_BYTES
            if overflow > 0:
                self._stderr_truncated = True
                del self._stderr_tail_bytes[:overflow]
            self._stderr_tail_bytes.extend(encoded)

    def _stderr_tail(self) -> str:
        with self._stderr_lock:
            tail = bytes(self._stderr_tail_bytes)
            truncated = self._stderr_truncated

        start = 0
        if truncated:
            while start < min(3, len(tail)) and tail[start] & 0xC0 == 0x80:
                start += 1
        rendered = tail[start:].decode("utf-8", errors="replace")
        return f"{_STDERR_TRUNCATION_MARKER}{rendered}" if truncated else rendered

    def _dispatch_server_request(
        self,
        msg: dict[str, JsonValue],
        proc: subprocess.Popen[str] | None,
        router: MessageRouter,
    ) -> None:
        with self._lifecycle_lock:
            epoch = self._process_epoch

        def reply(
            payload: JsonObject, *, wait_for_write: bool = True,
            serialized_line: bytes | None = None,
        ) -> None:
            # Never send an old approval onto a replacement transport. Recheck
            # at the write owner as well, since restart can race this snapshot.
            with self._operation(control=True) as operation:
                with self._lifecycle_lock:
                    if (
                        proc is not self._proc
                        or router is not self._router
                        or epoch != self._process_epoch
                        or self._closing
                    ):
                        return
                    operation.proc, operation.router, operation.epoch = proc, router, epoch
                    operation.generation_bound = True
                    # The callback (e.g. a human approval) may outlive the
                    # operation budget; its reply still gets a full write budget.
                    operation.deadline = time.monotonic() + self.config.operation_timeout_s
                self._write_message(
                    payload, proc=proc, wait_for_write=wait_for_write,
                    serialized_line=serialized_line,
                )

        def error_reply(message: str) -> tuple[JsonObject, bytes]:
            payload: JsonObject = {"id": msg["id"], "error": {"code": -32603, "message": message}}
            line = self._encode_message(payload)
            if len(line) > self.config.max_message_bytes:
                # Do not turn an oversized exception description into a failed
                # transport when the request ID and a short error still fit.
                payload = {"id": msg["id"], "error": {"code": -32603, "message": "callback failed"}}
                line = self._encode_message(payload)
            return payload, line

        if not self._server_request_slots.acquire(blocking=False):
            payload, line = error_reply("server-request callback capacity exhausted")
            reply(payload, wait_for_write=False, serialized_line=line)
            return

        def run() -> None:
            try:
                # Bind nested client operations for the entire callback, not
                # just its final reply. Old callbacks cannot issue new RPCs on
                # a replacement process after restart.
                with self._operation(control=True) as operation:
                    operation.proc, operation.router, operation.epoch = proc, router, epoch
                    operation.generation_bound = True
                    with self._lifecycle_lock:
                        if (
                            proc is not self._proc
                            or router is not self._router
                            or epoch != self._process_epoch
                            or self._closing
                        ):
                            return
                    try:
                        response = self._handle_server_request(msg)
                        if not isinstance(response, dict):
                            raise TypeError("server-request callback must return a JSON object")
                        # Validate the whole reply, including its echoed ID,
                        # before admission so a per-request error remains safe.
                        payload: JsonObject = {"id": msg["id"], "result": response}
                        line = self._encode_message(payload, allow_nan=False)
                        if len(line) > self.config.max_message_bytes:
                            raise ValueError(
                                "server-request callback response exceeds message limit"
                            )
                    except BaseException as error:
                        try:
                            description = f"server-request callback failed: {error}"[:1024]
                        except BaseException:
                            description = "server-request callback failed"
                        payload, line = error_reply(description)
                    reply(payload, serialized_line=line)
            except BaseException as error:
                if proc is not None:
                    self._abort_transport(proc, router, error)
            finally:
                self._server_request_slots.release()

        try:
            threading.Thread(target=run, daemon=True, name="codex-server-request").start()
        except BaseException:
            self._server_request_slots.release()
            raise

    def _handle_server_request(self, msg: dict[str, JsonValue]) -> JsonObject:
        method = msg["method"]
        params = msg.get("params")
        if not isinstance(method, str):
            return {}
        return self._approval_handler(
            method,
            params if isinstance(params, dict) else None,
        )

    def _writer_loop(
        self,
        proc: subprocess.Popen[str],
        router: MessageRouter,
        writes: queue.Queue[_Write | None],
        stopped: threading.Event,
    ) -> None:
        try:
            while not stopped.is_set():
                try:
                    pending = writes.get(timeout=0.05)
                except queue.Empty:
                    continue
                if pending is None:
                    break
                with pending.lock:
                    if pending.cancelled or pending.operation_cancelled.is_set():
                        pending.error = TransportClosedError("operation cancelled before write")
                    elif pending.deadline is not None and time.monotonic() >= pending.deadline:
                        pending.error = TimeoutError("operation deadline exceeded before write")
                    if pending.error is not None:
                        pending.done.set()
                        continue
                    pending.started = True
                try:
                    if stopped.is_set() or proc.stdin is None:
                        raise TransportClosedError("Codex process was closed")
                    proc.stdin.buffer.write(pending.line)
                    proc.stdin.buffer.flush()
                except BaseException as exc:
                    pending.error = exc
                    self._abort_transport(proc, router, exc)
                    break
                finally:
                    with pending.lock:
                        pending.done.set()
        finally:
            if proc.stdin is not None:
                try:
                    proc.stdin.close()
                except OSError:
                    pass

    @staticmethod
    def _encode_message(payload: JsonObject, *, allow_nan: bool = True) -> bytes:
        return json.dumps(payload, allow_nan=allow_nan).encode("utf-8") + b"\n"

    def _write_message(
        self, payload: JsonObject, *, proc: subprocess.Popen[str] | None = None,
        wait_for_write: bool = True,
        serialized_line: bytes | None = None,
    ) -> None:
        with self._operation() as operation:
            line = self._encode_message(payload) if serialized_line is None else serialized_line
            if len(line) > self.config.max_message_bytes:
                raise CodexError("outbound message size limit exceeded")
            pending = _Write(
                line, operation.deadline if wait_for_write else None, operation.cancelled
            )
            with self._lifecycle_lock:
                target = proc or self._proc
                if (
                    target is None
                    or target is not self._proc
                    or self._closing
                    or self._stopped.is_set()
                ):
                    raise TransportClosedError("Codex process is not running")
                if (
                    operation.proc is not None or operation.generation_bound
                ) and operation.proc is not target:
                    raise TransportClosedError("operation belongs to a previous transport")
                operation.proc, operation.router = target, self._router
                self._check_operation_before_write(operation)
                if (
                    "method" in payload
                    and payload["method"] not in _CONTROL_METHODS
                    and self._writes.qsize() >= self.config.max_in_flight_requests
                ):
                    # Cancelled queued frames may outlive their operation slot.
                    # They must not let replacement ordinary RPCs consume the
                    # bounded write headroom reserved for controls and replies.
                    raise CodexError("ordinary outbound message queue limit exceeded")
                try:
                    self._writes.put_nowait(pending)
                except queue.Full as exc:
                    raise CodexError("outbound message queue limit exceeded") from exc
            if not wait_for_write:
                # The bounded writer owns delivery and transport failure. The
                # stdout reader must keep routing while child stdin is blocked.
                return
            try:
                while not pending.done.is_set():
                    if pending.done.wait(self._check_operation(operation)):
                        break
                    operation.router.check_failure()
                    if self._stopped.is_set():
                        raise TransportClosedError("Codex process was closed during write")
            except BaseException as exc:
                with pending.lock:
                    ambiguous_write = pending.started and not pending.done.is_set()
                    if not pending.started:
                        pending.cancelled = True
                    completed_write = pending.done.is_set() and pending.error is None
                # A queued frame can be skipped; a completed frame's late
                # response can be ignored. An in-progress pipe write cannot be
                # retracted or safely reused, so that generation fails closed.
                if ambiguous_write:
                    self._abort_transport(target, operation.router, exc)
                if completed_write and isinstance(exc, (TimeoutError, TransportClosedError)) and (
                    operation.cancelled.is_set() or time.monotonic() >= operation.deadline
                ):
                    return  # Preserve ownership of a successfully sent start result.
                raise
            if pending.error is not None:
                raise pending.error

    def _check_operation_before_write(self, operation: _Operation) -> None:
        # Called under the lifecycle lock: do not invoke transport shutdown here.
        if operation.cancelled.is_set():
            raise TransportClosedError("operation cancelled before write")
        if time.monotonic() >= operation.deadline:
            raise TimeoutError("operation deadline exceeded before write")

    def _read_message(
        self,
        proc: subprocess.Popen[str] | None = None,
        *,
        dispatch: Callable[[dict[str, JsonValue]], None] | None = None,
        delivery_lock: LockType | None = None,
    ) -> dict[str, JsonValue]:
        target = proc or self._proc
        if target is None or target.stdout is None:
            raise TransportClosedError("Codex process is not running")

        # Measure the wire bytes before UTF-8 decoding or newline translation.
        line = target.stdout.buffer.readline(self.config.max_message_bytes + 1)
        with delivery_lock if delivery_lock is not None else nullcontext():
            if len(line) > self.config.max_message_bytes:
                raise CodexError("inbound message size limit exceeded")
            if not line:
                stderr_thread = self._stderr_thread
                if stderr_thread is not None and stderr_thread is not threading.current_thread():
                    stderr_thread.join(timeout=_STDERR_DRAIN_JOIN_TIMEOUT_S)
                raise TransportClosedError(
                    f"Codex process closed stdout. stderr_tail={self._stderr_tail()}"
                )

            try:
                message = json.loads(line.decode("utf-8"))
            except (UnicodeDecodeError, json.JSONDecodeError) as exc:
                raise CodexError(f"Invalid JSON-RPC line: {line!r}") from exc

            if not isinstance(message, dict):
                raise CodexError(f"Invalid JSON-RPC payload: {message!r}")
            if dispatch is not None:
                dispatch(message)
            return message


def default_codex_home() -> str:
    return str(Path.home() / ".codex")
