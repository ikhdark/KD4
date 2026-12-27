import sys
from pathlib import Path

_EXAMPLES_ROOT = Path(__file__).resolve().parents[1]
if str(_EXAMPLES_ROOT) not in sys.path:
    sys.path.insert(0, str(_EXAMPLES_ROOT))

from _bootstrap import ensure_local_sdk_src, runtime_config

ensure_local_sdk_src()

import asyncio

from openai_codex import (
    AsyncCodex,
    JsonRpcError,
    ServerBusyError,
    TurnRunError,
)


async def main() -> None:
    async with AsyncCodex(config=runtime_config()) as codex:
        thread = await codex.thread_start(
            model="gpt-5.4", config={"model_reasoning_effort": "high"}
        )

        try:
            turn = await thread.turn("Summarize retry best practices in 3 bullets.")
            result = await turn.run()
        except ServerBusyError as exc:
            print("Server overloaded after retries:", exc.message)
            return
        except JsonRpcError as exc:
            print(f"JSON-RPC error {exc.code}: {exc.message}")
            return
        except TurnRunError as exc:
            print("Turn failed or incomplete:", exc)
            return

        print("Text:", result.final_response)


if __name__ == "__main__":
    asyncio.run(main())
