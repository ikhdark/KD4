"""Bounded backoff for RPC rejections and explicitly retried callables."""

from __future__ import annotations

import random
import sys
import threading
import time
from contextvars import ContextVar
from typing import Callable, Iterator, TypeVar

from .errors import is_retryable_error

T = TypeVar("T")


_DEFAULT_ATTEMPTS = 3
_DEFAULT_INITIAL_DELAY_S = 0.25
_DEFAULT_MAX_DELAY_S = 2.0
_DEFAULT_JITTER = 0.2
_CALLER_RETRY = ContextVar("codex_caller_retry", default=False)


def _overload_delays(
    max_attempts: int = _DEFAULT_ATTEMPTS,
    initial_delay_s: float = _DEFAULT_INITIAL_DELAY_S,
    max_delay_s: float = _DEFAULT_MAX_DELAY_S,
    jitter_ratio: float = _DEFAULT_JITTER,
    timeout_s: float = 300.0,
) -> Iterator[float]:
    """Validate before sending; draw jitter only after an eligible rejection."""
    if not isinstance(max_attempts, int) or isinstance(max_attempts, bool):
        raise ValueError("max_attempts must be a finite integer")
    if max_attempts < 1:
        raise ValueError("max_attempts must be >= 1")
    for name, value in (
        ("initial_delay_s", initial_delay_s),
        ("max_delay_s", max_delay_s),
        ("jitter_ratio", jitter_ratio),
        ("timeout_s", timeout_s),
    ):
        if (
            not isinstance(value, (int, float))
            or isinstance(value, bool)
            or not -float("inf") < value < float("inf")
        ):
            raise ValueError(f"{name} must be finite")
    if initial_delay_s < 0:
        raise ValueError("initial_delay_s must be >= 0")
    if max_delay_s < 0:
        raise ValueError("max_delay_s must be >= 0")
    if not 0 <= jitter_ratio <= sys.float_info.max:
        raise ValueError("jitter_ratio must be nonnegative and representable as a float")
    if timeout_s <= 0 or timeout_s > threading.TIMEOUT_MAX:
        raise ValueError(f"timeout_s must be > 0 and at most {threading.TIMEOUT_MAX}")
    if max_delay_s > threading.TIMEOUT_MAX:
        raise ValueError(f"max_delay_s must be at most {threading.TIMEOUT_MAX}")

    def delays() -> Iterator[float]:
        delay = initial_delay_s
        for _ in range(1, max_attempts):
            base_delay = min(max_delay_s, delay)
            # Clamp the factor first: finite inputs must not overflow when multiplied.
            jitter = base_delay * min(jitter_ratio, max_delay_s / base_delay) if base_delay else 0.0
            yield min(
                max_delay_s,
                max(0.0, base_delay + random.uniform(-1.0, 1.0) * jitter),
            )
            delay = min(max_delay_s, delay * 2)

    return delays()


def retry_on_overload(
    op: Callable[[], T],
    *,
    max_attempts: int = _DEFAULT_ATTEMPTS,
    initial_delay_s: float = _DEFAULT_INITIAL_DELAY_S,
    max_delay_s: float = _DEFAULT_MAX_DELAY_S,
    jitter_ratio: float = _DEFAULT_JITTER,
    timeout_s: float = 300.0,
    _cancelled: threading.Event | None = None,
) -> T:
    """Retry explicitly replayable overload errors within one wall-clock budget.

    SDK operations enforce this budget during I/O; arbitrary callables must
    themselves be interruptible. A late callable result is never accepted.
    While this helper owns retries the client sends each RPC just once.
    """

    delays = _overload_delays(max_attempts, initial_delay_s, max_delay_s, jitter_ratio, timeout_s)
    deadline = time.monotonic() + timeout_s

    def remaining() -> float:
        if _cancelled is not None and _cancelled.is_set():
            raise TimeoutError("retry operation cancelled")
        budget = deadline - time.monotonic()
        if budget <= 0:
            raise TimeoutError("retry operation deadline exceeded")
        return budget

    while True:
        remaining()
        token = _CALLER_RETRY.set(True)
        try:
            result = op()
            remaining()
            return result
        except Exception as exc:
            if token.old_value is True or not is_retryable_error(exc):
                raise
            delay = next(delays, None)
            if delay is None:
                raise
        finally:
            _CALLER_RETRY.reset(token)
        if delay > 0:
            sleep_for = min(delay, remaining())
            if _cancelled is None:
                time.sleep(sleep_for)
            else:
                _cancelled.wait(sleep_for)
