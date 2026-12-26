from __future__ import annotations

from dataclasses import dataclass, field
from typing import AsyncIterator, Iterator

from .generated.v2_all import (
    AgentMessageThreadItem,
    ItemCompletedNotification,
    MessagePhase,
    SurfacedToolResult,
    ThreadItem,
    ThreadTokenUsage,
    ThreadTokenUsageUpdatedNotification,
    Turn,
    TurnCompletedNotification,
    TurnError,
    TurnItemsView,
    TurnStatus,
    TurnTiming,
)
from .models import Notification


@dataclass(slots=True)
class TurnResult:
    """Collected turn result; status and task postconditions determine success."""

    id: str
    status: TurnStatus
    error: TurnError | None
    started_at: int | None
    completed_at: int | None
    duration_ms: int | None
    final_response: str | None
    items: list[ThreadItem]
    usage: ThreadTokenUsage | None
    surfaced_result: SurfacedToolResult | None = None
    # Terminal host diagnostics; absence is not evidence of verified completion.
    timing: TurnTiming | None = None


def _agent_message_item_from_thread_item(
    item: ThreadItem,
) -> AgentMessageThreadItem | None:
    thread_item = item.root
    if isinstance(thread_item, AgentMessageThreadItem):
        return thread_item
    return None


def _final_assistant_response_from_items(items: list[ThreadItem]) -> str | None:
    last_unknown_phase_response: str | None = None

    for item in reversed(items):
        agent_message = _agent_message_item_from_thread_item(item)
        if agent_message is None or agent_message.interruption is not None:
            continue
        if agent_message.phase == MessagePhase.final_answer:
            return agent_message.text
        if agent_message.phase is None and last_unknown_phase_response is None:
            last_unknown_phase_response = agent_message.text

    return last_unknown_phase_response


class TurnRunError(RuntimeError):
    """A failed/incomplete turn; earlier tool effects may already be committed.

    Observations are retained without fetching history or replaying operations.
    ``terminal`` and ``result`` are absent when completion was not observed.
    """

    def __init__(
        self,
        message: str,
        *,
        turn_id: str,
        terminal: Turn | None = None,
        result: TurnResult | None = None,
        items: list[ThreadItem] | None = None,
        usage: ThreadTokenUsage | None = None,
        thread_id: str | None = None,
    ):
        super().__init__(message)
        self.turn_id = turn_id
        self.thread_id = thread_id
        self.terminal = terminal
        self.result = result
        self.items = result.items if result is not None else (items if items is not None else [])
        self.usage = result.usage if result is not None else usage
        self.error = terminal.error if terminal is not None else None
        self.final_response = (
            result.final_response
            if result is not None
            else _final_assistant_response_from_items(self.items)
        )
        self.surfaced_result = result.surfaced_result if result is not None else None


def _raise_for_failed_turn(
    turn: Turn, *, result: TurnResult | None = None, thread_id: str | None = None
) -> None:
    if turn.status != TurnStatus.failed:
        return
    if turn.error is not None and turn.error.message:
        message = turn.error.message
    else:
        message = f"turn failed with status {turn.status.value}"
    raise TurnRunError(message, turn_id=turn.id, terminal=turn, result=result, thread_id=thread_id)


@dataclass(slots=True)
class _TurnResultCollector:
    turn_id: str
    thread_id: str | None
    completed: TurnCompletedNotification | None = None
    items: list[ThreadItem] = field(default_factory=list)
    usage: ThreadTokenUsage | None = None

    def observe(self, event: Notification) -> None:
        payload = event.payload
        if isinstance(payload, TurnCompletedNotification):
            reported_turn_id = payload.turn.id
        elif isinstance(payload, (ItemCompletedNotification, ThreadTokenUsageUpdatedNotification)):
            reported_turn_id = payload.turn_id
        else:
            return
        if reported_turn_id != self.turn_id or (
            self.thread_id is not None and payload.thread_id != self.thread_id
        ):
            return
        self.thread_id = payload.thread_id
        if isinstance(payload, TurnCompletedNotification):
            self.completed = payload
        elif isinstance(payload, ItemCompletedNotification):
            self.items.append(payload.item)
        else:
            self.usage = payload.token_usage

    def run_error(self, error: Exception) -> TurnRunError:
        completed = self.completed
        return TurnRunError(
            str(error),
            turn_id=self.turn_id,
            terminal=completed.turn if completed else None,
            result=_turn_result(completed, self.items, self.usage) if completed else None,
            items=self.items,
            usage=self.usage,
            thread_id=self.thread_id,
        )

    def finish(self) -> TurnResult:
        return _finish_turn_result(
            self.completed, self.items, self.usage, turn_id=self.turn_id, thread_id=self.thread_id
        )


def _collect_turn_result(
    stream: Iterator[Notification], *, turn_id: str, thread_id: str | None = None
) -> TurnResult:
    collector = _TurnResultCollector(turn_id, thread_id)
    try:
        for event in stream:
            collector.observe(event)
    except Exception as error:
        raise collector.run_error(error) from error
    return collector.finish()


def _turn_result(
    completed: TurnCompletedNotification, items: list[ThreadItem], usage: ThreadTokenUsage | None
) -> TurnResult:
    turn = completed.turn
    # Only a full terminal view can supply missing item evidence.
    terminal_items = turn.items if turn.items_view == TurnItemsView.full else []
    result_items = items or terminal_items
    if items and terminal_items:
        # Use snapshot order while preserving richer streamed items and any
        # streamed-only evidence.
        observed = {item.root.id: item for item in items}
        result_items = [observed.pop(item.root.id, item) for item in terminal_items]
        result_items.extend(observed.values())
    surfaced_result = completed.surfaced_result or turn.surfaced_result
    timing = completed.timing if completed.timing is not None else turn.timing
    if surfaced_result is not None:
        final_response = surfaced_result.canonical_message
    elif timing is not None and timing.final_answer is not None:
        # A present receipt with no message explicitly rejects visible item fallback.
        message = timing.final_answer.message
        final_response = message.text if message is not None else None
    else:
        final_response = _final_assistant_response_from_items(result_items)
    return TurnResult(
        id=turn.id,
        status=turn.status,
        error=turn.error,
        started_at=turn.started_at,
        completed_at=turn.completed_at,
        duration_ms=turn.duration_ms,
        final_response=final_response,
        items=result_items,
        usage=usage,
        surfaced_result=surfaced_result,
        timing=timing,
    )


def _finish_turn_result(
    completed: TurnCompletedNotification | None,
    items: list[ThreadItem],
    usage: ThreadTokenUsage | None,
    *,
    turn_id: str,
    thread_id: str | None = None,
) -> TurnResult:
    if completed is None:
        raise TurnRunError(
            "turn completed event not received",
            turn_id=turn_id,
            items=items,
            usage=usage,
            thread_id=thread_id,
        )
    result = _turn_result(completed, items, usage)
    _raise_for_failed_turn(completed.turn, result=result, thread_id=completed.thread_id)
    return result


async def _collect_async_turn_result(
    stream: AsyncIterator[Notification], *, turn_id: str, thread_id: str | None = None
) -> TurnResult:
    collector = _TurnResultCollector(turn_id, thread_id)
    try:
        async for event in stream:
            collector.observe(event)
    except Exception as error:
        raise collector.run_error(error) from error
    return collector.finish()
