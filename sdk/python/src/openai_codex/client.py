import codecs
import io
import json
import logging
import math
import os
import queue
import selectors
import subprocess
import threading
import time
import uuid
from _thread import LockType, RLock
from contextlib import ExitStack, contextmanager
from dataclasses import dataclass, field
from pathlib import Path
from typing import BinaryIO, Callable, Iterator, TypeVar

from pydantic import BaseModel

from ._goal import _GoalOperationState
from ._message_router import MessageRouter, ResponseQueueItem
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
    ThreadTokenUsageUpdatedNotification,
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
_LATE_TURN_ACK_GRACE_S = 30.0
_STDERR_TAIL_MAX_BYTES = 64 * 1024
_PIPE_READ_BYTES = 8 * 1024
_PIPE_POLL_INTERVAL_S = 0.02
_INVALID_FRAME_PREVIEW_BYTES = 128
_STDERR_DRAIN_JOIN_TIMEOUT_S = 1.0
_STDERR_TRUNCATION_MARKER = f"[stderr truncated; showing last {_STDERR_TAIL_MAX_BYTES} bytes]\n"
_CONTROL_METHODS = frozenset({"turn/interrupt", "turn/steer"})


def _is_control_request(method: str, params: JsonObject | None) -> bool:
    return method in _CONTROL_METHODS or (
        method == "thread/goal/set"
        and params is not None
        and params.get("status") == ThreadGoalStatus.paused.value
        and "objective" not in params
    )


_LOGGER = logging.getLogger(__name__)
# Mirrors MAX_DEVICE_CODE_LIFETIME in codex-login. The native token exchange
# can take another 30 seconds; allow 30 more for publication and delivery.
_DEVICE_CODE_COMPLETION_TIMEOUT_S = 15 * 60 + 30 + 30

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
    proc: subprocess.Popen[bytes] | None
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
    lock: RLock = field(default_factory=RLock)
    users: int = 0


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


def _packaged_runtime_pin() -> dict[str, str] | None:
    from ._runtime_integrity import PIN_FILENAME, platform_tag, read_pin

    return read_pin(Path(__file__).with_name(PIN_FILENAME), platform_tag())


def _installed_codex_path() -> Path:
    from importlib.metadata import PackageNotFoundError, distribution
    from importlib.util import find_spec

    expected = _packaged_runtime_pin()
    try:
        spec = find_spec("codex_cli_bin")
    except (ImportError, ValueError):
        spec = None
    if spec is None or spec.origin is None:
        raise FileNotFoundError(
            "Unable to locate the pinned Codex runtime. Install the published SDK build "
            f"with its {RUNTIME_PKG_NAME} dependency, or set CodexConfig.codex_bin "
            "explicitly."
        )

    origin = Path(spec.origin).absolute()
    if expected is not None:
        from ._runtime_integrity import verify_runtime

        verify_runtime(origin.parent, expected)
        return origin.parent / "bin" / "codex.exe"

    # Source checkouts and older SDK wheels have no packaged digest pin.
    # Bind launch to the installed distribution without executing its wrapper.
    try:
        installed = distribution(RUNTIME_PKG_NAME)
    except PackageNotFoundError as exc:
        raise FileNotFoundError(f"Install the matching KD4 {RUNTIME_PKG_NAME} wheel.") from exc
    if origin.resolve() != Path(installed.locate_file("codex_cli_bin/__init__.py")).resolve():
        raise ValueError(f"The {RUNTIME_PKG_NAME} import resolves outside its installed distribution.")
    root = origin.resolve().parent
    for relative in ("codex-package.json", "bin/codex.exe"):
        if not (root / relative).is_file():
            raise FileNotFoundError(f"{RUNTIME_PKG_NAME} is installed but missing {root / relative}")
    return root / "bin" / "codex.exe"


def _installed_runtime_launch() -> tuple[Path, tuple[Path, ...]]:
    executable = _installed_codex_path()
    path_dir = executable.parent.parent / "codex-path"
    return executable, (path_dir,) if path_dir.is_dir() else ()


def _pipe_chunks(
    pipe: BinaryIO, proc: subprocess.Popen[bytes], stopped: threading.Event,
) -> Iterator[bytes]:
    """Read raw bytes; yield an empty chunk only on actual pipe EOF."""
    if os.name == "nt":
        from ._windows_pipes import NativeStopEvent, read_chunks

        assert isinstance(stopped, NativeStopEvent)
        yield from read_chunks(pipe, proc, stopped, _PIPE_READ_BYTES)
        return
    fd = pipe.fileno()
    with ExitStack() as stack:
        import array
        import fcntl
        import termios

        selector = stack.enter_context(selectors.DefaultSelector())
        selector.register(fd, selectors.EVENT_READ)
        count_buf = array.array("i", [0])

        def available() -> int | None:
            if not selector.select(0):
                return 0
            fcntl.ioctl(fd, termios.FIONREAD, count_buf)
            # This worker is the sole reader. Readiness with zero bytes is EOF.
            return count_buf[0] or None

        def wait_readable() -> bool:
            return bool(selector.select(_PIPE_POLL_INTERVAL_S))

        while not stopped.is_set():
            if proc.poll() is not None:
                # The root cannot write again. Snapshot the kernel backlog and
                # consume exactly those bytes before reporting exit; descendants
                # can neither keep an idle reader open nor extend this drain.
                remaining = available()
                while remaining and not stopped.is_set():
                    chunk = os.read(fd, min(remaining, _PIPE_READ_BYTES))
                    if not chunk:
                        yield b""
                        return
                    remaining -= len(chunk)
                    yield chunk
                if not stopped.is_set() and (remaining is None or available() is None):
                    yield b""
                return

            if wait_readable() and not stopped.is_set():
                chunk = os.read(fd, _PIPE_READ_BYTES)
                yield chunk
                if not chunk:
                    return


def _stdout_frames(
    chunks: Iterator[bytes], limit: int,
) -> Iterator[bytes | bytearray | CodexError]:
    pending = bytearray()
    for chunk in chunks:
        if not chunk:
            if pending:
                yield pending  # Preserve a final unterminated frame on actual EOF.
            yield b""
            return
        start = 0
        while start < len(chunk):
            newline = chunk.find(b"\n", start)
            stop = len(chunk) if newline == -1 else newline + 1
            if len(pending) + stop - start > limit:
                yield CodexError("inbound message size limit exceeded")
                return
            if newline == -1:
                pending.extend(chunk[start:stop])
                break
            if pending:
                pending.extend(chunk[start:stop])
                yield pending
                pending = bytearray()
            else:
                yield chunk[start:stop]
            start = stop


def _reject_json_constant(token: str) -> JsonValue:
    raise ValueError(f"nonfinite numeric token {token!r}")


def _parse_json_float(token: str) -> float:
    value = float(token)
    if not math.isfinite(value):
        raise ValueError("JSON number exceeds the finite float range")
    return value


def _prepend_path_dirs(env: dict[str, str], path_dirs: tuple[Path, ...]) -> None:
    if not path_dirs:
        return

    path_key = _path_env_key(env)
    windows = os.name == "nt"
    if windows:
        for key in list(env):
            if key.upper() == "PATH" and key != path_key:
                env.pop(key)

    path_sep = os.pathsep
    existing_path = env.get(path_key, "" if windows else os.defpath)
    path_dir_values = [str(path_dir) for path_dir in path_dirs]
    existing_entries = [
        entry
        for entry in existing_path.split(path_sep)
        if (entry or not windows) and entry not in path_dir_values
    ]
    env[path_key] = path_sep.join([*path_dir_values, *existing_entries])


def _path_env_key(env: dict[str, str]) -> str:
    if os.name != "nt":
        return "PATH"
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
        codex_bin = Path(config.codex_bin).absolute()
        if not codex_bin.is_absolute():
            # A Windows drive-relative path (e.g. D:bin) uses that drive's cwd.
            codex_bin = Path(os.path.abspath(config.codex_bin))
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
    only when intentionally using a specific local Codex executable. Relative
    executable paths are interpreted from the caller's working directory, not
    the runtime ``cwd`` or ``PATH``.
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
        self._late_start_slots = threading.BoundedSemaphore(self.config.max_in_flight_requests)
        self._proc: subprocess.Popen[bytes] | None = None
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
        previous = getattr(self._operation_local, "current", None)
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
            if previous is None:
                del self._operation_local.current
            else:
                self._operation_local.current = previous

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
        self, proc: subprocess.Popen[bytes], router: MessageRouter, error: BaseException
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
        proc: subprocess.Popen[bytes] | None = None
        try:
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
                    )
                ):
                    raise TransportClosedError("previous transport workers have not stopped")

                path_dirs: tuple[Path, ...] = ()
                if self.config.launch_args_override is not None:
                    args = list(self.config.launch_args_override)
                else:
                    if self.config.codex_bin is None:
                        codex_bin, path_dirs = _installed_runtime_launch()
                    else:
                        codex_bin = _resolve_codex_bin(self.config)
                    args = [str(codex_bin)]
                    for kv in self.config.config_overrides:
                        args.extend(["--config", kv])
                    args.extend(["app-server", "--listen", "stdio://"])

                env = os.environ.copy()
                if self.config.env:
                    env.update(self.config.env)
                _prepend_path_dirs(env, path_dirs)

                # Prepare state before Popen so rollback owns every new pipe
                # even if the first worker could not start.
                router = self._new_router()
                if os.name == "nt":
                    from ._windows_pipes import NativeStopEvent, Popen
                    stopped: threading.Event = NativeStopEvent()
                    launch = Popen
                else:
                    stopped = threading.Event()
                    launch = subprocess.Popen
                writes: queue.Queue[_Write | None] = queue.Queue(
                    self.config.max_in_flight_requests + self.config.max_control_requests + 5
                )
                proc = launch(
                    args,
                    stdin=subprocess.PIPE,
                    stdout=subprocess.PIPE,
                    stderr=subprocess.PIPE,
                    cwd=self.config.cwd,
                    env=env,
                )
                self._proc, self._router = proc, router
                self._stopped, self._writes = stopped, writes
                self._writer_thread = self._stderr_thread = self._reader_thread = None
                try:
                    with self._stderr_lock:
                        self._stderr_tail_bytes.clear()
                        self._stderr_truncated = False
                    self._writer_thread = threading.Thread(
                        target=self._writer_loop,
                        args=(proc, router, writes, stopped),
                        name="codex-stdin",
                        daemon=True,
                    )
                    self._writer_thread.start()
                    self._start_stderr_drain_thread(proc, stopped)
                    self._start_reader_thread(proc, router, stopped)
                    self._process_epoch += 1
                    if operation is not None:
                        operation.proc, operation.router = proc, router
                        operation.epoch = self._process_epoch
                except BaseException:
                    # Keep concurrent start/close from touching this provisional
                    # generation while the startup caller rolls it back.
                    self._closing = True
                    raise
                return True
        except BaseException:
            if proc is not None:
                try:
                    self._close_process(proc)
                except BaseException as cleanup_error:
                    try:
                        _LOGGER.error(
                            "Codex startup rollback failed (%s)", type(cleanup_error).__name__
                        )
                    except BaseException:
                        pass  # The original startup exception must win.
            raise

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
            proc = self._proc
        self._close_process(proc)

    def _close_process(self, proc: subprocess.Popen[bytes]) -> None:
        # The caller owns _closing. Never wait for a worker under the lifecycle lock.
        router, stopped, writes = self._router, self._stopped, self._writes
        pipe_owners = (
            (proc.stdin, self._writer_thread),
            (proc.stderr, self._stderr_thread),
            (proc.stdout, self._reader_thread),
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
                except (OSError, subprocess.TimeoutExpired):
                    pass
            for pipe, thread in pipe_owners:
                if thread is None or thread.ident is None:
                    if pipe is not None:
                        try:
                            pipe.close()
                        except OSError:
                            pass
                elif thread is not threading.current_thread():
                    thread.join(timeout=max(0.0, deadline - time.monotonic()))
        finally:
            with self._lifecycle_lock:
                # Keep an unreaped process reachable, and prohibit restart
                # while any old pipe owner remains alive.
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
            raise
        if not isinstance(result, dict):
            raise CodexError(f"{method} response must be a JSON object")
        return response_model.model_validate(result)

    def _request_raw(
        self, method: str, params: JsonObject | None = None, *,
        on_late_start: Callable[[str, queue.Queue[ResponseQueueItem]], bool] | None = None,
        unobserved_compaction: bool = False,
    ) -> JsonValue:
        """Send one bounded JSON-RPC operation through this transport generation."""
        control = _is_control_request(method, params)
        with self._operation(rpc_control=control) as operation:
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
                    request_id, control=control, unobserved_compaction=unobserved_compaction,
                )
            sent = received = transferred = False
            try:
                message: JsonObject = {"id": request_id, "method": method}
                if params is not None:
                    message["params"] = params
                self._write_message(message, proc=proc, control=control)
                sent = True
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
                        received = True
                        break
                    except queue.Empty:
                        continue
                if isinstance(item, BaseException):
                    raise item
                return item
            except (TimeoutError, TransportClosedError) as exc:
                if not sent or received:
                    raise
                if unobserved_compaction:
                    # Async cancellation or a deadline need not discard the exact
                    # ack if it arrives just after the caller stops waiting.
                    transferred = self._retain_late_compaction_ack(router, request_id, waiter)
                    raise
                if not isinstance(exc, TimeoutError) or on_late_start is None:
                    raise
                transferred = on_late_start(request_id, waiter)
                detail = (
                    "waiting a bounded time for an exact turn ID to interrupt"
                    if transferred else "late acknowledgment could not be retained"
                )
                raise TimeoutError(f"turn/start acceptance is indeterminate; {detail}") from exc
            finally:
                if not transferred:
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
                    deadline = operation.deadline
                    wait_timeout_s = None
                    if isinstance(response_root, ChatgptDeviceCodeLoginAccountResponse):
                        # The issuer's code lifetime is separate from the start RPC,
                        # and the response does not carry the issuer's exact expiry.
                        wait_timeout_s = _DEVICE_CODE_COMPLETION_TIMEOUT_S
                        deadline = time.monotonic() + wait_timeout_s
                    router.register_login(
                        response_root.login_id,
                        deadline=deadline,
                        reservation=reservation,
                        wait_timeout_s=wait_timeout_s,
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
        """Start compaction and retain its turn notifications for late attach."""
        return self.request(
            "thread/compact/start",
            {"threadId": thread_id},
            response_model=ThreadCompactStartResponse,
        )

    def _thread_compact_unobserved(self, thread_id: str) -> ThreadCompactStartResponse:
        result = self._request_raw(
            "thread/compact/start", {"threadId": thread_id}, unobserved_compaction=True,
        )
        if not isinstance(result, dict):
            raise CodexError("thread/compact/start response must be a JSON object")
        return ThreadCompactStartResponse.model_validate(result)

    def _retain_late_compaction_ack(
        self, router: MessageRouter, request_id: str, waiter: queue.Queue[ResponseQueueItem]
    ) -> bool:
        if not self._late_start_slots.acquire(blocking=False):
            return False

        def finish() -> None:
            try:
                # The reader settles the reservation before delivering the response.
                waiter.get(timeout=_LATE_TURN_ACK_GRACE_S)
            except queue.Empty:
                pass
            finally:
                router.discard_response_waiter(request_id)
                self._late_start_slots.release()

        try:
            threading.Thread(target=finish, name="codex-late-compaction-ack", daemon=True).start()
        except RuntimeError:
            self._late_start_slots.release()
            return False
        return True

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
        with self._operation(rpc_control=True) as operation:
            with self._thread_start_lock_inner(state.thread_id, operation):
                router = operation.router
                if not router.owns_goal(state) or state.is_finished():
                    return
                try:
                    self._bind_start_transport(operation)
                except TransportClosedError:
                    return  # The transport retired while waiting for ownership.
                try:
                    self.pause_goal(state.thread_id)
                except Exception as exc:
                    _LOGGER.warning("Could not confirm goal pause (%s)", type(exc).__name__)
                if router.owns_goal(state) and not state.is_finished():
                    self._interrupt_goal_operation(state, router)

    def _interrupt_goal_operation(self, state: _GoalOperationState, router: MessageRouter) -> None:
        turn_id = state.turn_for_interrupt()
        if turn_id is None:
            return
        try:
            self.turn_interrupt(state.thread_id, turn_id)
        except InvalidRequestError as exc:
            # An error string can name a turn belonging to someone else.
            # Use the current physical turn only when our own route observed it.
            next_turn_id = state.current_turn() if exc.message.startswith(
                "expected active turn id"
            ) else None
            if (
                not router.owns_goal(state)
                or state.is_finished()
                or next_turn_id is None
                or next_turn_id == turn_id
            ):
                _LOGGER.warning("Could not confirm goal turn interrupt (%s)", type(exc).__name__)
                return
            try:
                self.turn_interrupt(state.thread_id, next_turn_id)
            except Exception as retry_error:
                _LOGGER.warning(
                    "Could not confirm goal turn interrupt (%s)", type(retry_error).__name__
                )
        except Exception as exc:
            _LOGGER.warning("Could not confirm goal turn interrupt (%s)", type(exc).__name__)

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
        operation = self._operation_local.current
        self._bind_start_transport(operation)
        thread = self.thread_read(thread_id).thread
        if not isinstance(thread.status.root, IdleThreadStatus):
            raise InvalidRequestError(
                -32600,
                f"thread must be idle before starting a goal: {thread_id}",
            )
        if thread.path is None:
            raise InvalidRequestError(
                -32600,
                f"thread must be persisted before starting a goal: {thread_id}",
            )

        state = self.reserve_goal_operation(thread_id)
        activation_attempted = activated = False
        try:
            self.thread_goal_clear(thread_id)
            state.activate_turn_routing()
            activation_attempted = True
            self.thread_goal_set(
                thread_id,
                objective=objective,
                status=ThreadGoalStatus.active,
            )
            activated = True
            deadline = time.monotonic() + _GOAL_START_TIMEOUT_S
            turn_id = None
            while turn_id is None and time.monotonic() < deadline:
                timeout = min(self._check_operation(operation), deadline - time.monotonic())
                turn_id = state.wait_for_start(max(0.0, timeout))
            if turn_id is None:
                raise TimeoutError(
                    "timed out waiting for goal turn to start after "
                    f"{int(_GOAL_START_TIMEOUT_S)} seconds"
                )
            self._check_operation(operation)
            return state, turn_id
        except BaseException as exc:
            try:
                if activation_attempted and (
                    activated or not isinstance(exc, (InvalidRequestError, MethodNotFoundError))
                ):
                    with self._cleanup_operation(operation):
                        cleanup = self._operation_local.current
                        remaining = max(0.0, cleanup.deadline - time.monotonic())
                        if self._control_slots.acquire(timeout=remaining):
                            try:
                                self.cancel_goal_operation(state)
                            finally:
                                self._control_slots.release()
                        else:
                            _LOGGER.warning("Could not cancel goal: control admission timed out")
            finally:
                state.finish()
                operation.router.unregister_goal(state)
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
            detached = False

            def retain_late_start(request_id: str, waiter: queue.Queue[ResponseQueueItem]) -> bool:
                nonlocal detached
                detached = self._retain_late_turn_start(
                    operation, reservation, thread_id, request_id, waiter,
                )
                return detached

            try:
                result = self._request_raw("turn/start", payload, on_late_start=retain_late_start)
                if not isinstance(result, dict):
                    raise CodexError("turn/start response must be a JSON object")
                started = TurnStartResponse.model_validate(result)
                router.register_turn(started.turn.id, reservation=reservation)
                return started, operation
            finally:
                if not detached:
                    router.release_start(reservation)

    def _retain_late_turn_start(
        self, origin: _Operation, reservation: object, thread_id: str, request_id: str,
        waiter: queue.Queue[ResponseQueueItem],
    ) -> bool:
        if not self._late_start_slots.acquire(blocking=False):
            return False

        def finish() -> None:
            router = origin.router
            try:
                result = waiter.get(timeout=_LATE_TURN_ACK_GRACE_S)
                if isinstance(result, BaseException):
                    raise result
                if not isinstance(result, dict):
                    raise CodexError("late turn/start response must be a JSON object")
                turn_id = TurnStartResponse.model_validate(result).turn.id
                if not turn_id:
                    raise CodexError("late turn/start response has no turn ID")
                try:
                    # Claim and retire early events for this original ID only.
                    router.register_turn(turn_id, reservation=reservation)
                except (CodexError, RuntimeError):
                    # Pressure may fail a notification route while the accepted
                    # turn is still running. The exact interrupt remains valid.
                    pass
                try:
                    with self._cleanup_operation(origin):
                        cleanup = self._operation_local.current
                        if not self._control_slots.acquire(
                            timeout=max(0.0, cleanup.deadline - time.monotonic())
                        ):
                            raise TimeoutError("late turn interrupt admission deadline exceeded")
                        try:
                            self.turn_interrupt(thread_id, turn_id)
                        finally:
                            self._control_slots.release()
                finally:
                    router.unregister_turn(turn_id)
            except Exception as exc:
                _LOGGER.warning(
                    "Late turn/start could not confirm cleanup; outcome indeterminate (%s)",
                    type(exc).__name__,
                )
            finally:
                router.discard_response_waiter(request_id)
                router.release_start(reservation)
                self._late_start_slots.release()

        try:
            threading.Thread(target=finish, name="codex-late-turn-start", daemon=True).start()
        except RuntimeError:
            self._late_start_slots.release()
            return False
        return True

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
        """Retry explicit replayable overloads for a raw request.

        Use turn_start() for lifecycle starts that need notification ownership
        and late acknowledgment handling; this helper does not provide either.
        """
        with self._operation(rpc_control=_is_control_request(method, params)) as operation:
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
        with router.consume_turn(turn_id) as notifications:
            try:
                while True:
                    notification = notifications.get()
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
        """Start one turn and yield its text deltas, not its final result.

        Failed turns raise and interrupted turns end normally. Do not use
        normal iterator exhaustion as proof of success. Use a turn handle
        for raw progress and completion events, or use its run() to collect
        a final result instead of starting another turn.
        """
        started, origin = self._turn_start_owned(thread_id, text, params=params)
        turn_id = started.turn.id
        with origin.router.consume_turn(turn_id, register=False) as notifications:
            completed = failed = False
            try:
                while True:
                    notification = notifications.get()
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
                        with self._operation(rpc_control=True, expected_epoch=origin.epoch):
                            self.turn_interrupt(thread_id, turn_id)
                except BaseException:
                    if not failed:
                        raise
                finally:
                    origin.router.unregister_turn(turn_id)

    def _coerce_notification(self, method: str, params: object) -> Notification:
        params_dict = params if isinstance(params, dict) else {}

        model = NOTIFICATION_MODELS.get(method)
        if model is None:
            return Notification(method=method, payload=UnknownNotification(params=params_dict))

        try:
            # This authoritative outcome is a JSON Boolean, not a coercible
            # Python value. Keep public model construction and other wire fields unchanged.
            if (
                model is AccountLoginCompletedNotification
                and type(params_dict.get("success")) is not bool
            ):
                raise ValueError("login completion success must be a JSON Boolean")
            # These accounting snapshots contain only JSON-native fields, even in
            # nested coverage. Preserve enum decoding in other notification models.
            strict = True if model is ThreadTokenUsageUpdatedNotification else None
            payload = model.model_validate(params_dict, strict=strict)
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

    def _start_stderr_drain_thread(
        self, proc: subprocess.Popen[bytes], stopped: threading.Event,
    ) -> None:
        if proc.stderr is None:
            return
        stderr = proc.stderr

        def drain() -> None:
            decoder = io.IncrementalNewlineDecoder(
                codecs.getincrementaldecoder("utf-8")("replace"), True
            )
            try:
                for chunk in _pipe_chunks(stderr, proc, stopped):
                    self._append_stderr(decoder.decode(chunk))
                self._append_stderr(decoder.decode(b"", final=True))
            finally:
                stderr.close()

        self._stderr_thread = threading.Thread(target=drain, name="codex-stderr", daemon=True)
        self._stderr_thread.start()

    def _start_reader_thread(
        self, proc: subprocess.Popen[bytes], router: MessageRouter, stopped: threading.Event,
    ) -> None:
        """Start the sole stdout reader that fans messages into router queues."""
        if proc.stdout is None:
            return

        self._reader_thread = threading.Thread(
            target=self._reader_loop, args=(proc, router, stopped), name="codex-stdout", daemon=True
        )
        self._reader_thread.start()

    def _reader_loop(
        self, proc: subprocess.Popen[bytes], router: MessageRouter, stopped: threading.Event,
    ) -> None:
        """Deliver complete frames before publishing EOF or root-exit failure."""
        stdout = proc.stdout
        assert stdout is not None
        try:
            chunks = _pipe_chunks(stdout, proc, stopped)
            for line in _stdout_frames(chunks, self.config.max_message_bytes):
                if stopped.is_set():
                    return
                if isinstance(line, CodexError):
                    self._abort_transport(proc, router, line)
                    return
                if not line:
                    error = "Codex process closed stdout"
                    break
                msg = self._decode_message(line)
                if isinstance(msg, CodexError):
                    self._abort_transport(proc, router, msg)
                    return
                if "method" not in msg:
                    router.route_response(msg)
                elif "id" in msg:
                    # After root exit there is nobody left to receive a reply.
                    # Keep draining responses and notifications without callbacks.
                    if proc.poll() is None:
                        self._dispatch_server_request(msg, proc, router)
                else:
                    method = msg["method"]
                    if isinstance(method, str):
                        notification = self._coerce_notification(method, msg.get("params"))
                        router.route_notification(notification)
            else:
                if stopped.is_set():
                    return
                error = f"Codex process exited with code {proc.returncode}; stdout remained open"
            stderr_thread = self._stderr_thread
            if stderr_thread is not None:
                stderr_thread.join(timeout=_STDERR_DRAIN_JOIN_TIMEOUT_S)
            self._abort_transport(
                proc, router, TransportClosedError(f"{error}. stderr_tail={self._stderr_tail()}")
            )
        except BaseException as exc:
            self._abort_transport(proc, router, exc)
        finally:
            stdout.close()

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
        proc: subprocess.Popen[bytes] | None,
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
                        line = self._encode_message(payload, self.config.max_message_bytes)
                    except BaseException as error:
                        try:
                            description = f"server-request callback failed: {error}"[:1024]
                            description = description.encode("utf-8", "replace").decode("utf-8")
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
        proc: subprocess.Popen[bytes],
        router: MessageRouter,
        writes: queue.Queue[_Write | None],
        stopped: threading.Event,
    ) -> None:
        try:
            fd = proc.stdin.fileno() if proc.stdin is not None else None
            if os.name != "nt" and fd is not None:
                try:
                    os.set_blocking(fd, False)
                except OSError as exc:
                    self._abort_transport(proc, router, exc)
                    return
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
                    if os.name == "nt":
                        from ._windows_pipes import NativeStopEvent, write_frame

                        assert isinstance(stopped, NativeStopEvent)
                        write_frame(proc.stdin, proc, stopped, pending.line)
                    else:
                        assert fd is not None
                        view = memoryview(pending.line)
                        with selectors.DefaultSelector() as ready:
                            ready.register(fd, selectors.EVENT_WRITE)
                            while view:
                                if stopped.is_set():
                                    raise TransportClosedError("Codex process was closed")
                                try:
                                    view = view[os.write(fd, view):]
                                except BlockingIOError:
                                    ready.select(_PIPE_POLL_INTERVAL_S)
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
    def _encode_message(payload: JsonObject, max_bytes: int | None = None) -> bytes:
        encoder = json.JSONEncoder(allow_nan=False, ensure_ascii=False, separators=(",", ":"))
        if max_bytes is None:
            return encoder.encode(payload).encode("utf-8") + b"\n"

        def too_large() -> CodexError:
            return CodexError("outbound message size limit exceeded")

        # iterencode may materialize an entire escaped string token. First
        # bound every token, including keys, by a lower bound on the frame.
        # Traverse lazily so a huge rejected list needs only its nesting stack.
        remaining = max_bytes - 1  # trailing newline
        active: set[int] = set()

        def charge(size: int) -> None:
            nonlocal remaining
            remaining -= size
            if remaining < 0:
                raise too_large()

        def check(value: JsonValue) -> None:
            if isinstance(value, str):
                charge(len(value) + 2)
            elif isinstance(value, (dict, list, tuple)):
                owner = id(value)
                if owner in active:
                    raise ValueError("Circular reference detected")
                charge(2 + max(0, len(value) - 1))
                active.add(owner)
                try:
                    if isinstance(value, dict):
                        for key, member in value.items():
                            check(key)
                            charge(1)
                            check(member)
                    else:
                        for member in value:
                            check(member)
                finally:
                    active.remove(owner)
            else:
                charge(1)

        check(payload)
        frame = bytearray()
        for part in encoder.iterencode(payload):
            chunk = part.encode("utf-8")
            if len(chunk) >= max_bytes - len(frame):
                raise too_large()
            frame.extend(chunk)
        frame.append(10)
        return bytes(frame)

    def _write_message(
        self, payload: JsonObject, *, proc: subprocess.Popen[bytes] | None = None,
        wait_for_write: bool = True, control: bool = False,
        serialized_line: bytes | None = None,
    ) -> None:
        with self._operation() as operation:
            line = (self._encode_message(payload, self.config.max_message_bytes)
                    if serialized_line is None else serialized_line)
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
                    and not control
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

    @staticmethod
    def _decode_message(line: bytes | bytearray) -> JsonObject | CodexError:
        try:
            message = json.loads(
                line.decode("utf-8"),
                parse_constant=_reject_json_constant,
                parse_float=_parse_json_float,
            )
        except UnicodeDecodeError as exc:
            reason = f"UTF-8 decode error at byte {exc.start}: {exc.reason}"
        except json.JSONDecodeError as exc:
            reason = f"JSON decode error at character {exc.pos}: {exc.msg}"
        except (ValueError, RecursionError) as exc:
            reason = f"{type(exc).__name__}: {str(exc)[:128]}"
        else:
            if isinstance(message, dict):
                return message
            reason = f"expected a JSON object, got {type(message).__name__}"

        # Construct a fresh error without the decoder's exception or traceback,
        # which could otherwise keep the entire input and parsed objects alive.
        return CodexError(
            f"Invalid JSON-RPC frame ({len(line)} bytes): {reason}; "
            f"preview={line[:_INVALID_FRAME_PREVIEW_BYTES]!r}"
        )


def default_codex_home() -> str:
    return str(Path.home() / ".codex")
