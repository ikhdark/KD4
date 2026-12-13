import json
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
)
from openai_codex.types import (
    Personality,
    ReasoningSummary,
)

OUTPUT_SCHEMA = {
    "type": "object",
    "properties": {
        "summary": {"type": "string"},
        "actions": {
            "type": "array",
            "items": {"type": "string"},
        },
    },
    "required": ["summary", "actions"],
    "additionalProperties": False,
}

SUMMARY = ReasoningSummary.model_validate("concise")

PROMPT = (
    "Analyze a safe rollout plan for enabling a feature flag in production. "
    "Return JSON matching the requested schema."
)


async def main() -> None:
    async with AsyncCodex(config=runtime_config()) as codex:
        thread = await codex.thread_start(
            model="gpt-5.4", config={"model_reasoning_effort": "high"}
        )

        turn = await thread.turn(
            PROMPT,
            output_schema=OUTPUT_SCHEMA,
            personality=Personality.pragmatic,
            summary=SUMMARY,
        )
        result = await turn.run()
        if result.surfaced_result is not None:
            structured = result.surfaced_result.value
        elif result.final_response is not None:
            try:
                structured = json.loads(result.final_response)
            except json.JSONDecodeError as exc:
                raise RuntimeError("Expected JSON matching OUTPUT_SCHEMA") from exc
        else:
            raise RuntimeError("No structured result or final response")
        if not isinstance(structured, dict) or set(structured) != set(OUTPUT_SCHEMA["required"]):
            raise RuntimeError("Expected exactly the summary and actions keys")

        summary = structured["summary"]
        actions = structured["actions"]
        if (
            not isinstance(summary, str)
            or not isinstance(actions, list)
            or not all(isinstance(action, str) for action in actions)
        ):
            raise RuntimeError(
                f"Expected structured output with string summary/actions, got: {structured!r}"
            )

        print("Status:", result.status)
        print("summary:", summary)
        print("actions:")
        for action in actions:
            print("-", action)
        print("Items:", len(result.items))


if __name__ == "__main__":
    asyncio.run(main())
