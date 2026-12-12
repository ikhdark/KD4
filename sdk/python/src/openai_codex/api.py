from __future__ import annotations

import asyncio
from contextlib import suppress
from dataclasses import InitVar, dataclass, field
from pathlib import Path
from typing import AsyncIterator, Iterator

from ._approval_mode import (
    ApprovalMode as ApprovalMode,
    _approval_mode_override_settings,
    _approval_mode_settings,
)
from ._initialize_metadata import validate_initialize_metadata
from ._inputs import (
    ImageInput as ImageInput,
    Input as Input,
    InputItem as InputItem,
    LocalImageInput as LocalImageInput,
    MentionInput as MentionInput,
    RunInput,
    SkillInput as SkillInput,
    TextInput as TextInput,
    _normalize_run_input,
    _to_wire_input,
)
from ._login import (
    AsyncChatgptLoginHandle,
    AsyncDeviceCodeLoginHandle,
    ChatgptLoginHandle,
    DeviceCodeLoginHandle,
    async_start_chatgpt_login,
    async_start_device_code_login,
    start_chatgpt_login,
    start_device_code_login,
)
from ._message_router import MessageRouter
from ._presence import UNSET, Unset
from ._run import (
    TurnResult,
    _collect_async_turn_result,
    _collect_turn_result,
)
from .async_client import AsyncCodexClient
from .client import ApprovalHandler, CodexClient, CodexConfig, _Operation, _params_dict
from .errors import CodexError, InvalidRequestError, MethodNotFoundError, TransportClosedError
from .generated.v2_all import (
    AbsolutePathBuf,
    AdditionalContextEntry,
    AgentMessageThreadItem,
    FsReadFileRangeParams,
    FsReadFileRangeResponse,
    GetAccountParams,
    GetAccountResponse,
    MessagePhase,
    ModelListResponse,
    Personality,
    ReasoningEffort,
    ReasoningSummary,
    ResponseItem,
    SelectedCapabilityRoot,
    SortDirection,
    ThreadArchiveResponse,
    ThreadCompactStartResponse,
    ThreadForkParams,
    ThreadListCwdFilter,
    ThreadListParams,
    ThreadListResponse,
    ThreadReadResponse,
    ThreadResumeInitialTurnsPageParams,
    ThreadResumeParams,
    ThreadSetNameResponse,
    ThreadSortKey,
    ThreadSource,
    ThreadSourceKind,
    ThreadStartParams,
    ThreadStartSource,
    ThreadTurnsListParams,
    ThreadTurnsListResponse,
    Turn,
    TurnCompletedNotification,
    TurnInterruptResponse,
    TurnItemsView,
    TurnsPage,
    TurnStartParams,
    TurnStatus,
    TurnSteerResponse,
)
from .models import InitializeResponse, JsonObject, Notification


def _read_file_range_params(
    path: str, start: int, length: int, expected_revision: str | None
) -> JsonObject:
    return FsReadFileRangeParams(
        path=AbsolutePathBuf(root=path),
        start=start,
        len=length,
        expected_revision=expected_revision,
    ).model_dump(mode="json", by_alias=True, exclude_none=True)


@dataclass(frozen=True, slots=True)
class _RecordedAnswer:
    text: str | None = None
    verified_missing: bool = False


def _exact_recorded_answer(
    response: ThreadReadResponse, thread_id: str, turn_id: str, *, consistent_miss: bool
) -> _RecordedAnswer:
    if response.thread.id != thread_id:
        raise ValueError("thread/read returned a different thread")
    matches = [turn for turn in response.thread.turns if turn.id == turn_id]
    if len(matches) == 1:
        return _RecordedAnswer(_recorded_turn_answer(matches[0]))
    # A duplicate is not an absence, nor is a miss after conflicting reads.
    return _RecordedAnswer(verified_missing=consistent_miss and not matches)


def _recorded_turn_answer(turn: Turn) -> str | None:
    if turn.status != TurnStatus.completed or turn.items_view != TurnItemsView.full:
        return None
    if turn.surfaced_result is not None:
        text = turn.surfaced_result.canonical_message
    elif turn.timing is not None and turn.timing.final_answer is not None:
        message = turn.timing.final_answer.message
        text = message.text if message is not None else None
    else:
        answers = [
            item.root
            for item in turn.items
            if isinstance(item.root, AgentMessageThreadItem)
            and item.root.phase == MessagePhase.final_answer
        ]
        if len(answers) != 1 or answers[0].interruption is not None:
            return None
        text = answers[0].text
    return text if text and text.strip() else None


def _read_recorded_answer(
    client: CodexClient, thread_id: str, turn_id: str
) -> _RecordedAnswer:
    def page(cursor: str | None, limit: int, view: TurnItemsView) -> ThreadTurnsListResponse:
        params = ThreadTurnsListParams(
            thread_id=thread_id,
            cursor=cursor,
            limit=limit,
            sort_direction=SortDirection.desc,
            items_view=view,
        )
        return client.request(
            "thread/turns/list",
            _params_dict(params),
            response_model=ThreadTurnsListResponse,
        )

    # Share one operation budget across pagination and the compatibility path.
    # Re-read on every call rather than caching across a history change.
    with client._operation():
        consistent_miss = False
        paginated = False
        try:
            cursor = None
            seen_cursors: set[str] = set()
            while True:
                metadata = page(cursor, 64, TurnItemsView.not_loaded)
                paginated = True
                matches = [i for i, turn in enumerate(metadata.data) if turn.id == turn_id]
                if len(matches) > 1:
                    return _RecordedAnswer()
                if matches:
                    index = matches[0]
                    if metadata.data[index].status != TurnStatus.completed:
                        return _RecordedAnswer()
                    if index:
                        # Get an exclusive cursor immediately before the
                        # match. A turn ID is not an opaque protocol cursor.
                        prefix = page(cursor, index, TurnItemsView.not_loaded)
                        if (
                            prefix.next_cursor is None
                            or prefix.next_cursor in seen_cursors
                            or [turn.id for turn in prefix.data]
                            != [turn.id for turn in metadata.data[:index]]
                        ):
                            break
                        cursor = prefix.next_cursor
                    data = page(cursor, 1, TurnItemsView.full).data
                    if (
                        len(data) == 1
                        and data[0].id == turn_id
                        and data[0].items_view == TurnItemsView.full
                    ):
                        return _RecordedAnswer(_recorded_turn_answer(data[0]))
                    # History or the view changed between requests.
                    break
                cursor = metadata.next_cursor
                if cursor is None:
                    consistent_miss = True
                    break
                if cursor in seen_cursors:
                    break
                seen_cursors.add(cursor)
        except (MethodNotFoundError, InvalidRequestError):
            # Legacy runtimes may lack pagination; after a successful page,
            # a rejected request can instead mean the history has changed.
            consistent_miss = not paginated
        # Verify absence in one snapshot, retaining the full read as a
        # compatibility and recovery path. Inconsistency never enables fallback.
        return _exact_recorded_answer(
            client.thread_read(thread_id, include_turns=True),
            thread_id,
            turn_id,
            consistent_miss=consistent_miss,
        )


def _scoped_directory(cwd: str | Path) -> str:
    directory = Path(cwd)
    if not directory.is_absolute():
        raise ValueError("A scoped thread requires an absolute working directory")
    return str(directory)


class Codex:
    """Synchronous client for creating threads and running Codex turns.

    The client starts its runtime connection during construction. Use it as a
    context manager so resources are closed promptly.
    """

    def __init__(
        self, config: CodexConfig | None = None, *, approval_handler: ApprovalHandler | None = None
    ) -> None:
        """Use an optional synchronous server-request handler; defaults fail closed."""
        self._client = CodexClient(config=config, approval_handler=approval_handler)
        try:
            self._client.start()
            self._init = validate_initialize_metadata(
                self._client.initialize(
                    notification_opt_outs=("thread/status/changed", "thread/started"),
                )
            )
        except BaseException:
            try:
                self._client.close()
            except BaseException:
                pass  # Preserve the initialization failure, including interruptions.
            raise

    def __enter__(self) -> "Codex":
        return self

    def __exit__(self, _exc_type, _exc, _tb) -> None:
        self.close()

    @property
    def metadata(self) -> InitializeResponse:
        return self._init

    def close(self) -> None:
        self._client.close()

    def next_notification(self, timeout_s: float | None = None) -> Notification:
        """Consume global/account/warning events; stalled consumers remain bounded.

        Thread creation/status mirrors are intentionally opted out: this facade
        obtains creation from RPC replies and turn lifecycle from turn streams.
        """
        return self._client.next_notification(timeout_s)

    def login_chatgpt(self) -> ChatgptLoginHandle:
        """Start browser-based ChatGPT login and return its live handle."""
        return start_chatgpt_login(self._client)

    def login_chatgpt_device_code(self) -> DeviceCodeLoginHandle:
        """Start device-code ChatGPT login and return its live handle."""
        return start_device_code_login(self._client)

    def account(self, *, refresh_token: bool = False) -> GetAccountResponse:
        """Read the current Codex account state."""
        return self._client.account_read(GetAccountParams(refresh_token=refresh_token))

    def logout(self) -> None:
        """Clear the current Codex account session."""
        self._client.account_logout()

    def read_file_range(
        self, path: str, *, start: int, length: int, expected_revision: str | None = None
    ) -> FsReadFileRangeResponse:
        """Read a bounded range at an absolute runtime path without starting a turn."""
        params = _read_file_range_params(path, start, length, expected_revision)
        return self._client.request(
            "fs/readFileRange", params, response_model=FsReadFileRangeResponse
        )

    def start_scoped_thread(self, cwd: str | Path) -> Thread:
        """Start with directory-scoped instructions and no inherited conversation."""
        return self.thread_start(cwd=_scoped_directory(cwd))

    # BEGIN GENERATED: Codex.flat_methods
    def thread_start(
        self,
        *,
        approval_mode: ApprovalMode = ApprovalMode.deny_all,
        base_instructions: str | None = None,
        config: JsonObject | None = None,
        cwd: str | None = None,
        developer_instructions: str | None = None,
        experimental_raw_events: bool | None = None,
        model: str | None = None,
        permissions: str | None = None,
        personality: Personality | None = None,
        runtime_workspace_roots: list[AbsolutePathBuf] | None = None,
        selected_capability_roots: list[SelectedCapabilityRoot] | None = None,
        service_name: str | None = None,
        service_tier: str | None | Unset = UNSET,
        session_start_source: ThreadStartSource | None = None,
        thread_source: ThreadSource | None = None,
    ) -> Thread:
        """Create a new Codex conversation thread."""
        approval_policy = _approval_mode_settings(approval_mode)
        params = ThreadStartParams(
            approval_policy=approval_policy,
            base_instructions=base_instructions,
            config=config,
            cwd=cwd,
            developer_instructions=developer_instructions,
            experimental_raw_events=experimental_raw_events,
            model=model,
            permissions=permissions,
            personality=personality,
            runtime_workspace_roots=runtime_workspace_roots,
            selected_capability_roots=selected_capability_roots,
            service_name=service_name,
            **({"service_tier": service_tier} if service_tier is not UNSET else {}),
            session_start_source=session_start_source,
            thread_source=thread_source,
        )
        started = self._client.thread_start(params)
        return Thread(self._client, started.thread.id)

    def thread_list(
        self,
        *,
        ancestor_thread_id: str | None = None,
        archived: bool | None = None,
        cursor: str | None = None,
        cwd: ThreadListCwdFilter | None = None,
        limit: int | None = None,
        parent_thread_id: str | None = None,
        search_term: str | None = None,
        sort_direction: SortDirection | None = None,
        sort_key: ThreadSortKey | None = None,
        source_kinds: list[ThreadSourceKind] | None = None,
    ) -> ThreadListResponse:
        """List saved conversation threads."""
        params = ThreadListParams(
            ancestor_thread_id=ancestor_thread_id,
            archived=archived,
            cursor=cursor,
            cwd=cwd,
            limit=limit,
            parent_thread_id=parent_thread_id,
            search_term=search_term,
            sort_direction=sort_direction,
            sort_key=sort_key,
            source_kinds=source_kinds,
        )
        return self._client.thread_list(params)

    def thread_resume(
        self,
        thread_id: str,
        *,
        approval_mode: ApprovalMode | None = None,
        base_instructions: str | None = None,
        config: JsonObject | None = None,
        cwd: str | None = None,
        developer_instructions: str | None = None,
        exclude_turns: bool | None = None,
        history: list[ResponseItem] | None = None,
        initial_turns_page: ThreadResumeInitialTurnsPageParams | None = None,
        model: str | None = None,
        path: str | None = None,
        permissions: str | None = None,
        personality: Personality | None = None,
        runtime_workspace_roots: list[AbsolutePathBuf] | None = None,
        service_tier: str | None | Unset = UNSET,
    ) -> Thread:
        """Resume a thread and attach any requested page as ``initial_turns_page``."""
        approval_policy = _approval_mode_override_settings(approval_mode)
        params = ThreadResumeParams(
            thread_id=thread_id,
            approval_policy=approval_policy,
            base_instructions=base_instructions,
            config=config,
            cwd=cwd,
            developer_instructions=developer_instructions,
            exclude_turns=exclude_turns,
            history=history,
            initial_turns_page=initial_turns_page,
            model=model,
            path=path,
            permissions=permissions,
            personality=personality,
            runtime_workspace_roots=runtime_workspace_roots,
            **({"service_tier": service_tier} if service_tier is not UNSET else {}),
        )
        # Default to a lightweight resume without overriding explicit caller choices.
        # Keep the low-level API's full response and the nonexperimental default.
        resume_params: ThreadResumeParams | JsonObject = params
        if exclude_turns is None and self._client.config.experimental_api:
            resume_params = {**_params_dict(params), "excludeTurns": True}
        resumed = self._client.thread_resume(thread_id, resume_params)
        return Thread(
            self._client, resumed.thread.id, initial_turns_page=resumed.initial_turns_page
        )

    def thread_fork(
        self,
        thread_id: str,
        *,
        approval_mode: ApprovalMode | None = None,
        base_instructions: str | None = None,
        config: JsonObject | None = None,
        cwd: str | None = None,
        developer_instructions: str | None = None,
        exclude_turns: bool | None = True,
        last_turn_id: str | None = None,
        model: str | None = None,
        path: str | None = None,
        permissions: str | None = None,
        runtime_workspace_roots: list[AbsolutePathBuf] | None = None,
        service_tier: str | None | Unset = UNSET,
        thread_source: ThreadSource | None = None,
    ) -> Thread:
        """Fork a thread without projecting turns by default. None omits the wire field."""
        approval_policy = _approval_mode_override_settings(approval_mode)
        params = ThreadForkParams(
            thread_id=thread_id,
            approval_policy=approval_policy,
            base_instructions=base_instructions,
            config=config,
            cwd=cwd,
            developer_instructions=developer_instructions,
            exclude_turns=exclude_turns,
            last_turn_id=last_turn_id,
            model=model,
            path=path,
            permissions=permissions,
            runtime_workspace_roots=runtime_workspace_roots,
            **({"service_tier": service_tier} if service_tier is not UNSET else {}),
            thread_source=thread_source,
        )
        forked = self._client.thread_fork(thread_id, params)
        return Thread(self._client, forked.thread.id)

    def thread_archive(self, thread_id: str) -> ThreadArchiveResponse:
        """Archive a stored conversation thread."""
        return self._client.thread_archive(thread_id)

    def thread_unarchive(self, thread_id: str) -> Thread:
        """Restore an archived conversation thread."""
        unarchived = self._client.thread_unarchive(thread_id)
        return Thread(self._client, unarchived.thread.id)

    # END GENERATED: Codex.flat_methods

    def models(self, *, include_hidden: bool = False) -> ModelListResponse:
        """List available models reported by Codex."""
        return self._client.model_list(include_hidden=include_hidden)


class AsyncCodex:
    """Async mirror of :class:`Codex`.

    Prefer ``async with AsyncCodex()`` so initialization and shutdown are
    explicit and paired. The async client initializes lazily on context entry
    or first awaited API use.
    """

    def __init__(
        self, config: CodexConfig | None = None, *, approval_handler: ApprovalHandler | None = None
    ) -> None:
        """Use an optional synchronous server-request handler; defaults fail closed."""
        self._client = AsyncCodexClient(config=config, approval_handler=approval_handler)
        self._init: InitializeResponse | None = None
        self._initialized = False
        self._init_lock = asyncio.Lock()

    async def __aenter__(self) -> "AsyncCodex":
        await self._ensure_initialized()
        return self

    async def __aexit__(self, _exc_type, _exc, _tb) -> None:
        await self.close()

    async def _ensure_initialized(self) -> None:
        if self._initialized:
            return
        async with self._init_lock:
            if self._initialized:
                return
            try:
                await self._client.start()
                payload = await self._client.initialize(
                    notification_opt_outs=("thread/status/changed", "thread/started"),
                )
                self._init = validate_initialize_metadata(payload)
                self._initialized = True
            except BaseException:
                try:
                    await self._client.close()
                except BaseException:
                    pass  # Cleanup must not replace the original initialization failure.
                self._init = None
                self._initialized = False
                raise

    @property
    def metadata(self) -> InitializeResponse:
        if self._init is None:
            raise RuntimeError(
                "AsyncCodex is not initialized yet. Prefer `async with AsyncCodex()`; "
                "initialization also happens on first awaited API use."
            )
        return self._init

    async def close(self) -> None:
        async with self._init_lock:
            self._init = None
            self._initialized = False
            await self._client.close()

    async def next_notification(self) -> Notification:
        """Consume important global events; creation/status mirrors are opted out."""
        await self._ensure_initialized()
        return await self._client.next_notification()

    async def login_chatgpt(self) -> AsyncChatgptLoginHandle:
        """Start browser-based ChatGPT login and return its live handle."""
        await self._ensure_initialized()
        return await async_start_chatgpt_login(self)

    async def login_chatgpt_device_code(self) -> AsyncDeviceCodeLoginHandle:
        """Start device-code ChatGPT login and return its live handle."""
        await self._ensure_initialized()
        return await async_start_device_code_login(self)

    async def account(self, *, refresh_token: bool = False) -> GetAccountResponse:
        """Read the current Codex account state."""
        await self._ensure_initialized()
        return await self._client.account_read(GetAccountParams(refresh_token=refresh_token))

    async def logout(self) -> None:
        """Clear the current Codex account session."""
        await self._ensure_initialized()
        await self._client.account_logout()

    async def read_file_range(
        self, path: str, *, start: int, length: int, expected_revision: str | None = None
    ) -> FsReadFileRangeResponse:
        """Read a bounded range at an absolute runtime path without starting a turn."""
        params = _read_file_range_params(path, start, length, expected_revision)
        await self._ensure_initialized()
        return await self._client.request(
            "fs/readFileRange", params, response_model=FsReadFileRangeResponse
        )

    async def start_scoped_thread(self, cwd: str | Path) -> AsyncThread:
        """Start with directory-scoped instructions and no inherited conversation."""
        return await self.thread_start(cwd=_scoped_directory(cwd))

    # BEGIN GENERATED: AsyncCodex.flat_methods
    async def thread_start(
        self,
        *,
        approval_mode: ApprovalMode = ApprovalMode.deny_all,
        base_instructions: str | None = None,
        config: JsonObject | None = None,
        cwd: str | None = None,
        developer_instructions: str | None = None,
        experimental_raw_events: bool | None = None,
        model: str | None = None,
        permissions: str | None = None,
        personality: Personality | None = None,
        runtime_workspace_roots: list[AbsolutePathBuf] | None = None,
        selected_capability_roots: list[SelectedCapabilityRoot] | None = None,
        service_name: str | None = None,
        service_tier: str | None | Unset = UNSET,
        session_start_source: ThreadStartSource | None = None,
        thread_source: ThreadSource | None = None,
    ) -> AsyncThread:
        """Create a new Codex conversation thread."""
        await self._ensure_initialized()
        approval_policy = _approval_mode_settings(approval_mode)
        params = ThreadStartParams(
            approval_policy=approval_policy,
            base_instructions=base_instructions,
            config=config,
            cwd=cwd,
            developer_instructions=developer_instructions,
            experimental_raw_events=experimental_raw_events,
            model=model,
            permissions=permissions,
            personality=personality,
            runtime_workspace_roots=runtime_workspace_roots,
            selected_capability_roots=selected_capability_roots,
            service_name=service_name,
            **({"service_tier": service_tier} if service_tier is not UNSET else {}),
            session_start_source=session_start_source,
            thread_source=thread_source,
        )
        started = await self._client.thread_start(params)
        return AsyncThread(self, started.thread.id)

    async def thread_list(
        self,
        *,
        ancestor_thread_id: str | None = None,
        archived: bool | None = None,
        cursor: str | None = None,
        cwd: ThreadListCwdFilter | None = None,
        limit: int | None = None,
        parent_thread_id: str | None = None,
        search_term: str | None = None,
        sort_direction: SortDirection | None = None,
        sort_key: ThreadSortKey | None = None,
        source_kinds: list[ThreadSourceKind] | None = None,
    ) -> ThreadListResponse:
        """List saved conversation threads."""
        await self._ensure_initialized()
        params = ThreadListParams(
            ancestor_thread_id=ancestor_thread_id,
            archived=archived,
            cursor=cursor,
            cwd=cwd,
            limit=limit,
            parent_thread_id=parent_thread_id,
            search_term=search_term,
            sort_direction=sort_direction,
            sort_key=sort_key,
            source_kinds=source_kinds,
        )
        return await self._client.thread_list(params)

    async def thread_resume(
        self,
        thread_id: str,
        *,
        approval_mode: ApprovalMode | None = None,
        base_instructions: str | None = None,
        config: JsonObject | None = None,
        cwd: str | None = None,
        developer_instructions: str | None = None,
        exclude_turns: bool | None = None,
        history: list[ResponseItem] | None = None,
        initial_turns_page: ThreadResumeInitialTurnsPageParams | None = None,
        model: str | None = None,
        path: str | None = None,
        permissions: str | None = None,
        personality: Personality | None = None,
        runtime_workspace_roots: list[AbsolutePathBuf] | None = None,
        service_tier: str | None | Unset = UNSET,
    ) -> AsyncThread:
        """Resume a thread and attach any requested page as ``initial_turns_page``."""
        await self._ensure_initialized()
        approval_policy = _approval_mode_override_settings(approval_mode)
        params = ThreadResumeParams(
            thread_id=thread_id,
            approval_policy=approval_policy,
            base_instructions=base_instructions,
            config=config,
            cwd=cwd,
            developer_instructions=developer_instructions,
            exclude_turns=exclude_turns,
            history=history,
            initial_turns_page=initial_turns_page,
            model=model,
            path=path,
            permissions=permissions,
            personality=personality,
            runtime_workspace_roots=runtime_workspace_roots,
            **({"service_tier": service_tier} if service_tier is not UNSET else {}),
        )
        # Match the sync facade without changing the low-level response API.
        resume_params: ThreadResumeParams | JsonObject = params
        if exclude_turns is None and self._client._sync.config.experimental_api:
            resume_params = {**_params_dict(params), "excludeTurns": True}
        resumed = await self._client.thread_resume(thread_id, resume_params)
        return AsyncThread(self, resumed.thread.id, initial_turns_page=resumed.initial_turns_page)

    async def thread_fork(
        self,
        thread_id: str,
        *,
        approval_mode: ApprovalMode | None = None,
        base_instructions: str | None = None,
        config: JsonObject | None = None,
        cwd: str | None = None,
        developer_instructions: str | None = None,
        exclude_turns: bool | None = True,
        last_turn_id: str | None = None,
        model: str | None = None,
        path: str | None = None,
        permissions: str | None = None,
        runtime_workspace_roots: list[AbsolutePathBuf] | None = None,
        service_tier: str | None | Unset = UNSET,
        thread_source: ThreadSource | None = None,
    ) -> AsyncThread:
        """Fork a thread without projecting turns by default. None omits the wire field."""
        await self._ensure_initialized()
        approval_policy = _approval_mode_override_settings(approval_mode)
        params = ThreadForkParams(
            thread_id=thread_id,
            approval_policy=approval_policy,
            base_instructions=base_instructions,
            config=config,
            cwd=cwd,
            developer_instructions=developer_instructions,
            exclude_turns=exclude_turns,
            last_turn_id=last_turn_id,
            model=model,
            path=path,
            permissions=permissions,
            runtime_workspace_roots=runtime_workspace_roots,
            **({"service_tier": service_tier} if service_tier is not UNSET else {}),
            thread_source=thread_source,
        )
        forked = await self._client.thread_fork(thread_id, params)
        return AsyncThread(self, forked.thread.id)

    async def thread_archive(self, thread_id: str) -> ThreadArchiveResponse:
        """Archive a stored conversation thread."""
        await self._ensure_initialized()
        return await self._client.thread_archive(thread_id)

    async def thread_unarchive(self, thread_id: str) -> AsyncThread:
        """Restore an archived conversation thread."""
        await self._ensure_initialized()
        unarchived = await self._client.thread_unarchive(thread_id)
        return AsyncThread(self, unarchived.thread.id)

    # END GENERATED: AsyncCodex.flat_methods

    async def models(self, *, include_hidden: bool = False) -> ModelListResponse:
        await self._ensure_initialized()
        return await self._client.model_list(include_hidden=include_hidden)


@dataclass(slots=True)
class Thread:
    """Synchronous conversation thread used to run one or more turns."""

    _client: CodexClient
    id: str
    initial_turns_page: TurnsPage | None = field(
        default=None, kw_only=True, repr=False, compare=False
    )

    def fork(
        self,
        *,
        last_turn_id: str | None = None,
        exclude_turns: bool | None = True,
        permissions: str | None = None,
    ) -> Thread:
        """Fork this history for isolated work, omitting turns from the response by default."""
        forked = self._client.thread_fork(
            self.id,
            ThreadForkParams(
                thread_id=self.id,
                last_turn_id=last_turn_id,
                exclude_turns=exclude_turns,
                permissions=permissions,
            ),
        )
        return Thread(self._client, forked.thread.id)

    def run(
        self,
        input: RunInput,
        *,
        approval_mode: ApprovalMode | None = None,
        additional_context: dict[str, AdditionalContextEntry] | None = None,
        allow_no_prose: bool | None = None,
        cwd: str | None = None,
        effort: ReasoningEffort | None = None,
        model: str | None = None,
        output_schema: JsonObject | None = None,
        permissions: str | None = None,
        personality: Personality | None = None,
        responsesapi_client_metadata: dict[str, str] | None = None,
        runtime_workspace_roots: list[AbsolutePathBuf] | None = None,
        service_tier: str | None | Unset = UNSET,
        summary: ReasoningSummary | None = None,
        cancel_on_close: bool = True,
    ) -> TurnResult:
        """Start and collect a new turn; request interruption on premature exit by default."""
        turn = self.turn(
            input,
            approval_mode=approval_mode,
            additional_context=additional_context,
            allow_no_prose=allow_no_prose,
            cwd=cwd,
            effort=effort,
            model=model,
            output_schema=output_schema,
            permissions=permissions,
            personality=personality,
            responsesapi_client_metadata=responsesapi_client_metadata,
            runtime_workspace_roots=runtime_workspace_roots,
            service_tier=service_tier,
            summary=summary,
        )
        return turn.run(cancel_on_close=cancel_on_close)

    # BEGIN GENERATED: Thread.flat_methods
    def turn(
        self,
        input: RunInput,
        *,
        approval_mode: ApprovalMode | None = None,
        additional_context: dict[str, AdditionalContextEntry] | None = None,
        allow_no_prose: bool | None = None,
        cwd: str | None = None,
        effort: ReasoningEffort | None = None,
        model: str | None = None,
        output_schema: JsonObject | None = None,
        permissions: str | None = None,
        personality: Personality | None = None,
        responsesapi_client_metadata: dict[str, str] | None = None,
        runtime_workspace_roots: list[AbsolutePathBuf] | None = None,
        service_tier: str | None | Unset = UNSET,
        summary: ReasoningSummary | None = None,
    ) -> TurnHandle:
        """Start a turn and return a handle for streaming or control."""
        wire_input = _to_wire_input(_normalize_run_input(input))
        approval_policy = _approval_mode_override_settings(approval_mode)
        params = TurnStartParams(
            thread_id=self.id,
            input=wire_input,
            approval_policy=approval_policy,
            additional_context=additional_context,
            allow_no_prose=allow_no_prose,
            cwd=cwd,
            effort=effort,
            model=model,
            output_schema=output_schema,
            permissions=permissions,
            personality=personality,
            responsesapi_client_metadata=responsesapi_client_metadata,
            runtime_workspace_roots=runtime_workspace_roots,
            **({"service_tier": service_tier} if service_tier is not UNSET else {}),
            summary=summary,
        )
        turn, origin = self._client._turn_start_owned(self.id, wire_input, params=params)
        return TurnHandle(self._client, self.id, turn.turn.id, _origin=origin)

    # END GENERATED: Thread.flat_methods

    def read(self, *, include_turns: bool = False) -> ThreadReadResponse:
        """Read this thread, optionally including its turn history."""
        return self._client.thread_read(self.id, include_turns=include_turns)

    def recorded_answer(self, turn_id: str, *, fallback: RunInput | None = None) -> str | None:
        """Read one completed final answer by ID without starting work by default.

        An explicit `fallback` supplies new input using the current defaults, and
        starts a turn only if a consistent history read verifies that the ID is
        absent. A miss is not proof that earlier work had no effects: do not
        supply fallback as a retry of uncertain work. Existing turns without
        a recoverable answer (including active, interrupted, failed, silent, or
        ambiguous turns) never start fallback. To deliberately start new work
        with turn settings, call `run()` or `turn()` directly.
        """
        answer = _read_recorded_answer(self._client, self.id, turn_id)
        if answer.verified_missing and fallback is not None:
            return self.run(fallback).final_response
        return answer.text

    def set_name(self, name: str) -> ThreadSetNameResponse:
        return self._client.thread_set_name(self.id, name)

    def compact(self) -> ThreadCompactStartResponse:
        """Start compaction without retaining the acknowledged turn's events."""
        return self._client._thread_compact_unobserved(self.id)


@dataclass(slots=True)
class AsyncThread:
    """Asynchronous conversation thread used to run one or more turns."""

    _codex: AsyncCodex
    id: str
    initial_turns_page: TurnsPage | None = field(
        default=None, kw_only=True, repr=False, compare=False
    )

    async def fork(
        self,
        *,
        last_turn_id: str | None = None,
        exclude_turns: bool | None = True,
        permissions: str | None = None,
    ) -> AsyncThread:
        """Fork this history for isolated work, omitting turns from the response by default."""
        return await self._codex.thread_fork(
            self.id,
            last_turn_id=last_turn_id,
            exclude_turns=exclude_turns,
            permissions=permissions,
        )

    async def run(
        self,
        input: RunInput,
        *,
        approval_mode: ApprovalMode | None = None,
        additional_context: dict[str, AdditionalContextEntry] | None = None,
        allow_no_prose: bool | None = None,
        cwd: str | None = None,
        effort: ReasoningEffort | None = None,
        model: str | None = None,
        output_schema: JsonObject | None = None,
        permissions: str | None = None,
        personality: Personality | None = None,
        responsesapi_client_metadata: dict[str, str] | None = None,
        runtime_workspace_roots: list[AbsolutePathBuf] | None = None,
        service_tier: str | None | Unset = UNSET,
        summary: ReasoningSummary | None = None,
        cancel_on_close: bool = True,
    ) -> TurnResult:
        """Start and collect a new turn; request interruption on premature exit by default."""
        turn = await self.turn(
            input,
            approval_mode=approval_mode,
            additional_context=additional_context,
            allow_no_prose=allow_no_prose,
            cwd=cwd,
            effort=effort,
            model=model,
            output_schema=output_schema,
            permissions=permissions,
            personality=personality,
            responsesapi_client_metadata=responsesapi_client_metadata,
            runtime_workspace_roots=runtime_workspace_roots,
            service_tier=service_tier,
            summary=summary,
        )
        return await turn.run(cancel_on_close=cancel_on_close)

    # BEGIN GENERATED: AsyncThread.flat_methods
    async def turn(
        self,
        input: RunInput,
        *,
        approval_mode: ApprovalMode | None = None,
        additional_context: dict[str, AdditionalContextEntry] | None = None,
        allow_no_prose: bool | None = None,
        cwd: str | None = None,
        effort: ReasoningEffort | None = None,
        model: str | None = None,
        output_schema: JsonObject | None = None,
        permissions: str | None = None,
        personality: Personality | None = None,
        responsesapi_client_metadata: dict[str, str] | None = None,
        runtime_workspace_roots: list[AbsolutePathBuf] | None = None,
        service_tier: str | None | Unset = UNSET,
        summary: ReasoningSummary | None = None,
    ) -> AsyncTurnHandle:
        """Start a turn and return a handle for streaming or control."""
        await self._codex._ensure_initialized()
        wire_input = _to_wire_input(_normalize_run_input(input))
        approval_policy = _approval_mode_override_settings(approval_mode)
        params = TurnStartParams(
            thread_id=self.id,
            input=wire_input,
            approval_policy=approval_policy,
            additional_context=additional_context,
            allow_no_prose=allow_no_prose,
            cwd=cwd,
            effort=effort,
            model=model,
            output_schema=output_schema,
            permissions=permissions,
            personality=personality,
            responsesapi_client_metadata=responsesapi_client_metadata,
            runtime_workspace_roots=runtime_workspace_roots,
            **({"service_tier": service_tier} if service_tier is not UNSET else {}),
            summary=summary,
        )
        turn, origin = await self._codex._client._turn_start_owned(
            self.id,
            wire_input,
            params=params,
        )
        return AsyncTurnHandle(self._codex, self.id, turn.turn.id, _origin=origin)

    # END GENERATED: AsyncThread.flat_methods

    async def read(self, *, include_turns: bool = False) -> ThreadReadResponse:
        """Read this thread, optionally including its turn history."""
        await self._codex._ensure_initialized()
        return await self._codex._client.thread_read(self.id, include_turns=include_turns)

    async def recorded_answer(
        self, turn_id: str, *, fallback: RunInput | None = None
    ) -> str | None:
        """Read one completed final answer by ID without starting work by default.

        An explicit `fallback` supplies new input using the current defaults, and
        starts a turn only if a consistent history read verifies that the ID is
        absent. A miss is not proof that earlier work had no effects: do not
        supply fallback as a retry of uncertain work. Existing turns without
        a recoverable answer (including active, interrupted, failed, silent, or
        ambiguous turns) never start fallback. To deliberately start new work
        with turn settings, call `run()` or `turn()` directly.
        """
        await self._codex._ensure_initialized()
        answer = await self._codex._client._run_sync(
            lambda: _read_recorded_answer(self._codex._client._sync, self.id, turn_id)
        )
        if answer.verified_missing and fallback is not None:
            return (await self.run(fallback)).final_response
        return answer.text

    async def set_name(self, name: str) -> ThreadSetNameResponse:
        await self._codex._ensure_initialized()
        return await self._codex._client.thread_set_name(self.id, name)

    async def compact(self) -> ThreadCompactStartResponse:
        """Start compaction without retaining the acknowledged turn's events."""
        await self._codex._ensure_initialized()
        return await self._codex._client._thread_compact_unobserved(self.id)


@dataclass(slots=True)
class TurnHandle:
    """Control and consume a synchronous turn after it has started."""

    _client: CodexClient
    thread_id: str
    id: str
    _closed: bool = field(default=False, init=False, repr=False)
    _consumer: object = field(default_factory=object, init=False, repr=False, compare=False)
    _epoch: int = field(init=False, repr=False)
    _router: MessageRouter = field(init=False, repr=False)
    _origin: InitVar[_Operation | None] = field(default=None, kw_only=True)

    def __post_init__(self, _origin: _Operation | None) -> None:
        if _origin is None:
            with self._client._lifecycle_lock:
                self._epoch = self._client.process_epoch
                self._router = self._client._router
        else:
            self._epoch = _origin.epoch
            self._router = _origin.router

    def _ensure_current(self) -> None:
        if self._closed:
            raise TransportClosedError("turn handle is closed")
        if self._client.process_epoch != self._epoch:
            raise TransportClosedError("turn handle belongs to a closed Codex process")

    def close(self, *, cancel: bool = False) -> None:
        """Detach by default; optionally interrupt before releasing the route."""
        if self._closed:
            return
        try:
            if cancel:
                self.interrupt()
        finally:
            if not self._closed:
                self._closed = True
                self._router.unregister_turn(self.id, owner=self._consumer)

    abandon = close

    def __del__(self) -> None:
        try:
            self.close()
        except Exception:
            pass

    def steer(
        self, input: RunInput, *, client_user_message_id: str | None = None
    ) -> TurnSteerResponse:
        """Send input to this active turn, optionally attaching a correlation ID."""
        self._ensure_current()
        items = _to_wire_input(_normalize_run_input(input))
        with self._client._operation(rpc_control=True, expected_epoch=self._epoch):
            return self._client.turn_steer(
                self.thread_id, self.id, items, client_user_message_id=client_user_message_id
            )

    def interrupt(self) -> TurnInterruptResponse:
        """Request interruption of this active turn."""
        self._ensure_current()
        with self._client._operation(rpc_control=True, expected_epoch=self._epoch):
            return self._client.turn_interrupt(self.thread_id, self.id)

    def stream(self, *, cancel_on_close: bool = False) -> Iterator[Notification]:
        """Yield this turn's raw notifications to one consumer; detach on close by default."""
        self._ensure_current()
        with self._router.consume_turn(self.id, owner=self._consumer) as notifications:
            if self._closed:
                # Close may have won after the initial check but before registration.
                self._router.unregister_turn(self.id, owner=self._consumer)
                self._ensure_current()
            completion = None
            try:
                while True:
                    event = notifications.get()
                    if (
                        event.method == "turn/completed"
                        and isinstance(event.payload, TurnCompletedNotification)
                        and event.payload.turn.id == self.id
                    ):
                        if event.payload.thread_id != self.thread_id:
                            raise CodexError("turn completion returned a different thread")
                        completion = event
                        break
                    yield event
            except GeneratorExit:
                raise
            except BaseException:
                # An interrupt failure must not replace the original exception.
                with suppress(BaseException):
                    self.close(cancel=cancel_on_close and completion is None)
                raise
            finally:
                self.close(cancel=cancel_on_close and completion is None)
        # Release the route even if the caller stops iterating at completion.
        if completion is not None:
            yield completion

    def run(self, *, cancel_on_close: bool = True) -> TurnResult:
        """Collect this started turn; request interruption on premature exit by default."""
        stream = self.stream(cancel_on_close=cancel_on_close)
        try:
            result = _collect_turn_result(stream, turn_id=self.id, thread_id=self.thread_id)
        except BaseException:
            with suppress(BaseException):
                stream.close()
            raise
        else:
            stream.close()
            return result


@dataclass(slots=True)
class AsyncTurnHandle:
    """Control and consume an asynchronous turn after it has started."""

    _codex: AsyncCodex
    thread_id: str
    id: str
    _closed: bool = field(default=False, init=False, repr=False)
    _consumer: object = field(default_factory=object, init=False, repr=False, compare=False)
    _epoch: int = field(init=False, repr=False)
    _router: MessageRouter = field(init=False, repr=False)
    _origin: InitVar[_Operation | None] = field(default=None, kw_only=True)

    def __post_init__(self, _origin: _Operation | None) -> None:
        if _origin is None:
            with self._codex._client._sync._lifecycle_lock:
                self._epoch = self._codex._client.process_epoch
                self._router = self._codex._client._sync._router
        else:
            self._epoch = _origin.epoch
            self._router = _origin.router

    def _ensure_current(self) -> None:
        if self._closed:
            raise TransportClosedError("turn handle is closed")
        if not self._codex._initialized or self._codex._client.process_epoch != self._epoch:
            raise TransportClosedError("turn handle belongs to a closed Codex process")

    async def close(self, *, cancel: bool = False) -> None:
        """Detach by default; optionally interrupt before releasing the route."""
        if self._closed:
            return
        try:
            if cancel:
                await self.interrupt()
        finally:
            if not self._closed:
                self._closed = True
                self._router.unregister_turn(self.id, owner=self._consumer)

    abandon = close

    def __del__(self) -> None:
        try:
            if not self._closed:
                self._closed = True
                self._router.unregister_turn(self.id, owner=self._consumer)
        except Exception:
            pass

    async def steer(
        self, input: RunInput, *, client_user_message_id: str | None = None
    ) -> TurnSteerResponse:
        """Send input to this active turn, optionally attaching a correlation ID."""
        self._ensure_current()
        items = _to_wire_input(_normalize_run_input(input))
        return await self._codex._client._run_sync(
            lambda: self._codex._client._sync.turn_steer(
                self.thread_id, self.id, items, client_user_message_id=client_user_message_id
            ),
            expected_epoch=self._epoch,
            control=True,
        )

    async def interrupt(self) -> TurnInterruptResponse:
        """Request interruption of this active turn."""
        self._ensure_current()
        return await self._codex._client._run_sync(
            lambda: self._codex._client._sync.turn_interrupt(self.thread_id, self.id),
            expected_epoch=self._epoch,
            control=True,
        )

    async def stream(self, *, cancel_on_close: bool = False) -> AsyncIterator[Notification]:
        """Yield this turn's raw notifications to one consumer; detach on close by default."""
        self._ensure_current()
        with self._router.consume_turn(self.id, owner=self._consumer) as notifications:
            if self._closed:
                # Close may have won after the initial check but before registration.
                self._router.unregister_turn(self.id, owner=self._consumer)
                self._ensure_current()
            completion = None
            try:
                while True:
                    self._ensure_current()
                    event = await notifications.get_async()
                    self._ensure_current()
                    if (
                        event.method == "turn/completed"
                        and isinstance(event.payload, TurnCompletedNotification)
                        and event.payload.turn.id == self.id
                    ):
                        if event.payload.thread_id != self.thread_id:
                            raise CodexError("turn completion returned a different thread")
                        completion = event
                        break
                    yield event
            except GeneratorExit:
                raise
            except BaseException:
                # An interrupt failure must not replace the original exception.
                with suppress(BaseException):
                    await self.close(cancel=cancel_on_close and completion is None)
                raise
            finally:
                await self.close(cancel=cancel_on_close and completion is None)
        # Release the route even if the caller stops iterating at completion.
        if completion is not None:
            yield completion

    async def run(self, *, cancel_on_close: bool = True) -> TurnResult:
        """Collect this started turn; request interruption on premature exit by default."""
        stream = self.stream(cancel_on_close=cancel_on_close)
        try:
            result = await _collect_async_turn_result(
                stream, turn_id=self.id, thread_id=self.thread_id
            )
        except BaseException:
            with suppress(BaseException):
                await stream.aclose()
            raise
        else:
            await stream.aclose()
            return result
