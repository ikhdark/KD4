# FAQ

## Is the Python SDK stable?

The source retains the upstream beta API and package name; APIs may change
before `1.0`. This local Windows-only KD4 checkout is not a published SDK.
`pip install openai-codex` installs the upstream distribution, not the code here.
Use the [local setup guide](getting-started.md) and select your KD4 executable
with `CodexConfig.codex_bin`.

## Why does the SDK install a runtime package?

The SDK and runtime packages are versioned independently. `pyproject.toml`
pins one compatible runtime dependency for dependency-resolving installations.
Without `CodexConfig.codex_bin`, the SDK uses that bundled runtime and does not
search `PATH`. An explicit local executable bypasses bundled-runtime discovery.

## Thread vs turn

- A `Thread` is conversation state.
- A `Turn` is one model execution inside that thread.
- Multi-turn chat means multiple turns on the same `Thread`.

## `run()` vs `stream()`

- `Thread.run(...)` starts a turn and returns `TurnResult`.
- `TurnHandle.run()` / `AsyncTurnHandle.run()` consumes events for an existing turn handle and
  returns the same `TurnResult` shape.
- `TurnHandle.stream()` / `AsyncTurnHandle.stream()` yields decoded `Notification`
  objects. Known payloads are typed; unknown payloads are exposed as `UnknownNotification`.

Choose `run()` for most apps. Choose `stream()` for progress UIs, custom timeout logic, or custom
parsing.

## Sync vs async clients

- `Codex` is the sync public API.
- `AsyncCodex` is an async replica of the same public API shape.
- Prefer `async with AsyncCodex()` for async code. It is the standard path for
  explicit startup/shutdown, and `AsyncCodex` initializes lazily on context
  entry or first awaited API use.

If your app is not already async, stay with `Codex`.

## How do I log in?

- `login_api_key(...)` authenticates immediately with an API key.
- `login_chatgpt()` starts browser login and returns a handle with `auth_url`.
- `login_chatgpt_device_code()` starts device-code login and returns a handle
  with `verification_url` and `user_code`.
- Interactive handles expose `wait()` for the matching
  `account/login/completed` notification and `cancel()` to stop that attempt.
- `account()` reads the current account state, and `logout()` clears it.

## Public kwargs are snake_case

Public API keyword names are snake_case. The SDK still maps them to wire camelCase under the hood.

If you are migrating older code, update these names:

- Wire `approvalPolicy` -> curated `approval_mode` (`ApprovalMode`), not `approval_policy`
- `baseInstructions` -> `base_instructions`
- `developerInstructions` -> `developer_instructions`
- `modelProvider` -> `model_provider`
- `modelProviders` -> `model_providers`
- `sortKey` -> `sort_key`
- `sourceKinds` -> `source_kinds`
- `outputSchema` -> `output_schema`

## How do I choose sandbox access?

The `sandbox=` keyword remains accepted for compatibility on threads and turns:

```python
from openai_codex import Sandbox

thread = codex.thread_start(sandbox=Sandbox.full_access)
result = thread.run("Review this repository.")
```

KD4 always runs with full filesystem and network access, including when
`Sandbox.read_only` or `Sandbox.workspace_write` is requested or `sandbox=` is
omitted. These legacy values do not enforce restrictions. Approval policy and
project/hook trust remain independent; full access does not bypass them.

This behavior applies to the local KD4 executable, not necessarily the upstream
runtime bundled with the SDK.

## Which thread lifecycle methods are available?

The public API uses explicit lifecycle calls:

- `thread_start(...)` to create new threads
- `thread_resume(thread_id, ...)` to continue existing threads
- `thread_fork(thread_id, ...)` to branch a conversation; `last_turn_id` optionally selects the cutoff
- `thread_archive(thread_id)` and `thread_unarchive(thread_id)` for stored threads
- `thread_list(...)` to discover stored threads

## Why does constructor fail?

`Codex()` is eager: it starts transport and calls `initialize` in `__init__`.

Common causes:

- installation is incomplete and the pinned `openai-codex-cli-bin` dependency is missing
- local `codex_bin` override points to a missing file
- a custom local Codex executable does not support the SDK operation being used

## Why does a turn "hang"?

A turn is complete only when `turn/completed` arrives for that turn ID.

- `run()` waits for this automatically.
- With `stream()`, keep consuming notifications until completion.

## How do I retry safely?

Use `retry_on_overload(...)` for transient overload failures (`ServerBusyError`).

Do not blindly retry all errors. For `InvalidParamsError` or
`MethodNotFoundError`, fix the input or select a runtime that supports the operation.
Once a turn handle is returned, buffered collection failures raise `TurnRunError`
with observed items, usage, and any terminal result. Start errors propagate directly;
an unacknowledged start can have an unknown outcome. Earlier tools may already have
completed; inspect the available receipts before retrying.

## Common pitfalls

- Starting a new thread for every prompt when you wanted continuity.
- Forgetting to `close()` (or not using context managers).
- Reading `Turn.items` from live start/completed payloads instead of using `TurnResult.items`.
- Mixing SDK input classes with raw dicts incorrectly.
