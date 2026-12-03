"""Bounded notification storage with nonblocking producers and sticky failure."""

from __future__ import annotations

import asyncio
import json
import queue
import threading
import time
from collections import deque
from copy import copy

from ._presence import UNSET, Unset
from .errors import CodexError, JsonRpcError
from .models import Notification, UnknownNotification


class _NotificationBufferFull(CodexError):
    def __init__(self, *, item_limit: bool = False, oversized: bool = False) -> None:
        super().__init__("notification buffer limit exceeded")
        self.item_limit = item_limit
        self.oversized = oversized


def _copy_failure(exc: BaseException) -> BaseException:
    if isinstance(exc, JsonRpcError):
        return type(exc)(exc.code, exc.message, exc.data)
    try:
        copied = copy(exc)
        if copied is not exc:
            return copied
    except Exception:
        pass
    return CodexError(f"notification routing failed ({type(exc).__name__})")


class _StickyFailure:
    """Own a detached exception prototype and never raise it directly."""

    def __init__(self, exc: BaseException) -> None:
        self._prototype = _copy_failure(exc)
        self._prototype.__traceback__ = None
        self._prototype.__cause__ = None
        self._prototype.__context__ = None

    def exception(self) -> BaseException:
        return _copy_failure(self._prototype)


def _json_ascii_size(value: object) -> int:
    # Preserve the former json.dumps(..., ensure_ascii=True) charge, including
    # default separators. Bound temporary space even for one huge string.
    if isinstance(value, str):
        if value.isascii() and value.isprintable() and '"' not in value and "\\" not in value:
            return len(value) + 2
        return 2 + sum(
            len(json.dumps(value[start:start + 4096])) - 2
            for start in range(0, len(value), 4096)
        )
    if isinstance(value, (list, tuple)):
        return 2 + 2 * max(len(value) - 1, 0) + sum(map(_json_ascii_size, value))
    if isinstance(value, dict):
        if not all(isinstance(key, str) for key in value):
            # Wire objects and model_dump(mode="json") use string keys. Keep
            # the json module's coercion for scalar keys from direct callers.
            def key_size(key: object) -> int:
                if isinstance(key, str):
                    return _json_ascii_size(key)
                return len(json.dumps({key: None})) - len("{: null}")
        else:
            key_size = _json_ascii_size
        return 2 + 2 * max(len(value) - 1, 0) + sum(
            key_size(key) + 2 + _json_ascii_size(member)
            for key, member in value.items()
        )
    return len(json.dumps(value))


class _NotificationSize:
    """Compute one byte charge, lazily, across an event's admission retries."""

    def __init__(self, notification: Notification) -> None:
        self._notification = notification
        self._size: int | None = None

    def get(self) -> int:
        if self._size is not None:
            return self._size
        notification = self._notification
        payload = notification.payload
        params = (
            payload.params
            if isinstance(payload, UnknownNotification)
            else payload.model_dump(mode="json", warnings=False)
        )
        # Default ensure_ascii=True makes character and UTF-8 byte counts equal.
        self._size = _json_ascii_size({"method": notification.method, "params": params})
        return self._size


class _BufferBudget:
    def __init__(self, max_items: int = 4096, max_bytes: int = 64 * 1024 * 1024) -> None:
        self.max_items = max_items
        self.max_bytes = max_bytes
        self.items = 0
        self.bytes = 0
        self._lock = threading.Lock()

    def reserve(self, size: int) -> int:
        with self._lock:
            if size > self.max_bytes:
                raise _NotificationBufferFull(oversized=True)
            if self.items >= self.max_items or self.bytes + size > self.max_bytes:
                raise _NotificationBufferFull(item_limit=self.items >= self.max_items)
            self.items += 1
            self.bytes += size
        return size

    def release(self, size: int) -> None:
        with self._lock:
            self.items -= 1
            self.bytes -= size


class _NotificationQueue:
    def __init__(
        self,
        budget: _BufferBudget | None = None,
        timeout_s: float = 300.0,
        *,
        operation_deadline: bool = False,
    ) -> None:
        self._budget = budget if budget is not None else _BufferBudget()
        self._items: deque[tuple[Notification, int]] = deque()
        self._buffered_bytes = 0
        self._condition = threading.Condition()
        self._failure: _StickyFailure | None = None
        self._async_waiters: set[tuple[asyncio.AbstractEventLoop, asyncio.Future[None]]] = set()
        self.timeout_s = timeout_s
        self.deadline = time.monotonic() + timeout_s if operation_deadline else None

    def put(
        self,
        item: Notification | BaseException,
        *,
        terminal: bool = False,
        size: _NotificationSize | None = None,
        start_timeout_s: float | None | Unset = UNSET,
    ) -> bool:
        if isinstance(item, BaseException):
            self.fail(item)
            return False
        with self._condition:
            if self._failure is not None:
                return False  # A route may be unregistered concurrently with delivery.
            now = time.monotonic() if terminal or start_timeout_s is not UNSET else None
            if now is not None and self.deadline is not None and now >= self.deadline:
                return False
            if size is None:
                size = _NotificationSize(item)
            charged = self._budget.reserve(size.get())
            self._items.append((item, charged))
            self._buffered_bytes += charged
            if terminal or start_timeout_s is None:
                self.deadline = None
            elif now is not None and not isinstance(start_timeout_s, Unset):
                self.deadline = now + start_timeout_s
            self._condition.notify()
            self._notify_async_locked()
            return True

    def buffered_size(self, *, items: bool = False) -> int:
        """Return retained pressure for router-owned overflow isolation."""
        with self._condition:
            return len(self._items) if items else self._buffered_bytes

    def put_reserved(self, item: Notification, size: int) -> None:
        """Transfer an already charged early event without releasing its budget."""
        with self._condition:
            self._items.append((item, size))
            self._buffered_bytes += size
            self._condition.notify()
            self._notify_async_locked()

    def __del__(self) -> None:
        # A completed goal may outlive its router, then be abandoned by its caller.
        for _, size in self._items:
            self._budget.release(size)

    def get(self, timeout: float | None = None) -> Notification:
        if timeout is not None and not 0 <= timeout <= threading.TIMEOUT_MAX:
            raise ValueError(f"timeout must be finite and nonnegative, at most {threading.TIMEOUT_MAX}")
        now = time.monotonic()
        deadline = now + (self.timeout_s if timeout is None else timeout)
        with self._condition:
            while True:
                if self._failure is not None and not self._items:
                    raise self._failure.exception()
                now = time.monotonic()
                if self.deadline is not None and now >= self.deadline:
                    raise TimeoutError("notification operation deadline exceeded")
                if self._items:
                    item, size = self._items.popleft()
                    self._buffered_bytes -= size
                    self._budget.release(size)
                    return item
                remaining = deadline - now
                if remaining <= 0:
                    if timeout is None:
                        raise TimeoutError("notification wait deadline exceeded")
                    raise queue.Empty
                if self.deadline is not None:
                    remaining = min(remaining, self.deadline - now)
                self._condition.wait(remaining)

    @staticmethod
    def _complete_async_waiter(waiter: asyncio.Future[None]) -> None:
        if not waiter.done():
            waiter.set_result(None)

    def _notify_async_locked(self) -> None:
        # Detach before scheduling so a burst coalesces to one wake per waiter.
        waiters, self._async_waiters = self._async_waiters, set()
        for loop, waiter in waiters:
            try:
                loop.call_soon_threadsafe(self._complete_async_waiter, waiter)
            except RuntimeError:
                pass  # Its event loop has already closed.

    async def get_async(self) -> Notification:
        """Wait on publication without polling or retaining a blocked OS thread."""
        loop = asyncio.get_running_loop()
        deadline = time.monotonic() + self.timeout_s
        while True:
            with self._condition:
                try:
                    return self.get(0.0)
                except queue.Empty:
                    pass
                remaining = deadline - time.monotonic()
                if self.deadline is not None:
                    remaining = min(remaining, self.deadline - time.monotonic())
                if remaining <= 0:
                    raise TimeoutError("notification wait deadline exceeded")
                waiter = loop.create_future()
                registration = (loop, waiter)
                # Empty-check and subscription share the producer's lock.
                self._async_waiters.add(registration)
            try:
                # On Python 3.10 wait_for can swallow cancellation if its
                # inner future completes concurrently. Wait only for the
                # wakeup, then recheck the queue without consuming on cancel.
                await asyncio.wait((waiter,), timeout=remaining)
            finally:
                with self._condition:
                    self._async_waiters.discard(registration)
                waiter.cancel()

    def fail(self, exc: BaseException | _StickyFailure, *, drain: bool = False) -> None:
        with self._condition:
            if self._failure is None:
                self._failure = exc if isinstance(exc, _StickyFailure) else _StickyFailure(exc)
            while self._items and not drain:
                _, size = self._items.popleft()
                self._buffered_bytes -= size
                self._budget.release(size)
            self._condition.notify_all()
            self._notify_async_locked()
