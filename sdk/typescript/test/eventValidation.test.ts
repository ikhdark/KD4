import assert from "node:assert/strict";
import test from "node:test";
import { validateThreadEvent } from "../src/eventValidation.ts";

const toolCall = {
  id: "item_1",
  type: "code_mode_tool_call",
  call_id: "tool-call",
  parent_call_id: null,
  parent_cell_id: "cell",
  runtime_tool_call_id: "runtime-call",
  tool: "local_test",
  content_items: null,
  success: null,
  error: null,
  duration_ms: null,
};

test("normalizes the v2 inProgress status without rewriting the original event", () => {
  for (const type of ["item.started", "item.updated", "item.completed"]) {
    const event = { type, item: { ...toolCall, status: "inProgress" } };
    assert.deepEqual(validateThreadEvent(event), {
      type,
      item: { ...toolCall, status: "in_progress" },
    });
    assert.equal(event.item.status, "inProgress");
  }
});

test("preserves existing tool statuses and rejects malformed known items", () => {
  for (const status of ["in_progress", "completed", "failed"]) {
    const event = { type: "item.updated", item: { ...toolCall, status } };
    assert.deepEqual(validateThreadEvent(event), event);
  }
  assert.throws(
    () => validateThreadEvent({ type: "item.started", item: { ...toolCall, status: "running" } }),
    /malformed known event/,
  );
  assert.throws(
    () => validateThreadEvent({
      type: "item.started",
      item: { ...toolCall, status: "inProgress", runtime_tool_call_id: "" },
    }),
    /malformed known event/,
  );
});
