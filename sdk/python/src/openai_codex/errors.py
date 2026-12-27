"""SDK error mapping and JSON-RPC replay authorization."""

from __future__ import annotations

from typing import Any

_OVERLOADED_ERROR_CODE = -32001
_LEGACY_PREADMISSION_OVERLOAD_MESSAGES = frozenset(
    {"Server overloaded; retry later.", "Serialized request queue is full"}
)


class CodexError(Exception):
    """Base exception for SDK errors."""


class JsonRpcError(CodexError):
    """Raw JSON-RPC error wrapper from the server."""

    _request_method: str | None = None

    def __init__(self, code: int, message: str, data: Any = None):
        super().__init__(f"JSON-RPC error {code}: {message}")
        self.code = code
        self.message = message
        self.data = data


class TransportClosedError(CodexError):
    """Raised when the Codex transport closes unexpectedly."""


class CodexRpcError(JsonRpcError):
    """Base typed error for JSON-RPC failures."""


class ParseError(CodexRpcError):
    """Raised when a request or response cannot be parsed."""


class InvalidRequestError(CodexRpcError):
    """Raised when the runtime rejects the request shape."""


class MethodNotFoundError(CodexRpcError):
    """Raised when the requested operation is unavailable."""


class InvalidParamsError(CodexRpcError):
    """Raised when an operation receives invalid parameters."""


class InternalRpcError(CodexRpcError):
    """Raised when the runtime reports an internal RPC failure."""


class ServerBusyError(CodexRpcError):
    """Server reported overload; retry permission is determined separately."""


class RetryLimitExceededError(ServerBusyError):
    """Server exhausted an internal retry budget."""


def _contains_retry_limit_text(message: str) -> bool:
    lowered = message.lower()
    return "retry limit" in lowered or "too many failed attempts" in lowered


def _structured_overload_retryable(code: int, data: Any) -> bool | None:
    if (
        code == _OVERLOADED_ERROR_CODE
        and isinstance(data, dict)
        and isinstance(data.get("reason"), str)
        and isinstance(data.get("retryable"), bool)
    ):
        return data["retryable"]
    return None


def _is_legacy_preadmission_overload(code: int, message: str, data: Any) -> bool:
    # Older local runtimes rejected these requests before accepting any work,
    # without structured error data. Do not retry other bare server errors.
    return (
        code == _OVERLOADED_ERROR_CODE
        and data is None
        and message in _LEGACY_PREADMISSION_OVERLOAD_MESSAGES
    )


def _can_replay_overload(code: int, message: str, data: Any) -> bool:
    # Only the RPC overload contract or an exact legacy preadmission error
    # authorizes replay. A server's internal retry budget or nested error
    # details do not describe whether it accepted the top-level request.
    retryable = _structured_overload_retryable(code, data)
    if retryable is not None:
        return retryable
    return _is_legacy_preadmission_overload(code, message, data)


def _has_overload_diagnostic(data: Any) -> bool:
    if not isinstance(data, dict):
        return False
    # Preserve typed diagnostics for named error-info fields, without treating
    # arbitrary descendants (or this diagnostic) as replay authorization.
    return any(
        isinstance(info, str) and info.lower() == "server_overloaded"
        for info in (data.get("codex_error_info"), data.get("codexErrorInfo"), data.get("errorInfo"))
    )


def map_jsonrpc_error(code: int, message: str, data: Any = None) -> JsonRpcError:
    """Map a raw JSON-RPC error into a richer SDK exception class."""

    if code == -32700:
        return ParseError(code, message, data)
    if code == -32600:
        return InvalidRequestError(code, message, data)
    if code == -32601:
        return MethodNotFoundError(code, message, data)
    if code == -32602:
        return InvalidParamsError(code, message, data)
    if code == -32603:
        return InternalRpcError(code, message, data)

    if -32099 <= code <= -32000:
        retryable = _structured_overload_retryable(code, data)
        if retryable is False:
            return CodexRpcError(code, message, data)
        if _contains_retry_limit_text(message):
            return RetryLimitExceededError(code, message, data)
        if _can_replay_overload(code, message, data) or _has_overload_diagnostic(data):
            return ServerBusyError(code, message, data)
        return CodexRpcError(code, message, data)

    return JsonRpcError(code, message, data)


def is_retryable_error(exc: BaseException) -> bool:
    """True if the RPC error explicitly permits overload replay."""

    if not isinstance(exc, JsonRpcError) or not _can_replay_overload(
        exc.code, exc.message, exc.data
    ):
        return False
    # Keep the standalone classifier usable with raw SDK errors. For an
    # actual stdio response, even an outer helper must respect its method.
    method = exc._request_method
    if method is None or exc.data is None:
        return True

    from .generated.v2_all import OverloadReason

    reason = exc.data["reason"]
    if reason == OverloadReason.transport_egress.value:
        return method == "thread/turns/list"  # Only a read-only history page.
    if reason == OverloadReason.in_flight_task_capacity.value:
        return method == "turn/start"
    return reason in (
        OverloadReason.transport_ingress.value,
        OverloadReason.serialized_request_queue.value,
    )
