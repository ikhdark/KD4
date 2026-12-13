import sys
from pathlib import Path

_EXAMPLES_ROOT = Path(__file__).resolve().parents[1]
if str(_EXAMPLES_ROOT) not in sys.path:
    sys.path.insert(0, str(_EXAMPLES_ROOT))

from _bootstrap import ensure_local_sdk_src, runtime_config

ensure_local_sdk_src()

import asyncio

from openai_codex import AsyncCodex
from openai_codex._run import _TurnResultCollector


async def main() -> None:
    async with AsyncCodex(config=runtime_config()) as codex:
        thread = await codex.thread_start(
            model="gpt-5.4", config={"model_reasoning_effort": "high"}
        )
        turn = await thread.turn("Explain SIMD in 3 short bullets.")

        event_count = 0
        saw_started = False
        saw_delta = False
        collector = _TurnResultCollector(turn.id, turn.thread_id)

        async for event in turn.stream():
            event_count += 1
            collector.observe(event)
            if event.method == "turn/started":
                saw_started = True
                print("stream.started")
                continue
            if event.method == "item/agentMessage/delta":
                delta = event.payload.delta
                if delta:
                    if not saw_delta:
                        print("progress> ", end="", flush=True)
                    print(delta, end="", flush=True)
                    saw_delta = True
                continue

        if saw_delta:
            print()
        # Reuse the local SDK's terminal selection without consuming the stream twice.
        result = collector.finish()
        if result.surfaced_result is not None:
            print("result>", result.surfaced_result.value)
        elif result.final_response is not None:
            print("assistant>", result.final_response)

        print("stream.started.seen:", saw_started)
        print("stream.completed:", result.status.value)
        print("events.count:", event_count)


if __name__ == "__main__":
    asyncio.run(main())
