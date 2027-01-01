// Puts the files that only this session changed back to the bytes with which a check last passed.
function installRestoredFiles({publishPlan}) {
  Object.defineProperty(globalThis, "restore_last_pass", {
    value: async function restore_last_pass(call_id) {
      if (call_id !== undefined && typeof call_id !== "string")
        throw new TypeError("restore_last_pass expects the call_id of a failed check");
      const {replace = [], add = [], remove = [], kept = [], reason} = await capability("failed_check")({
        operation: "originals", ...(call_id !== undefined && {call_id}),
      });
      const restored = [...replace, ...add, ...remove].map(([path]) => path);
      if (!restored.length) return {patch: null, restored, kept, ...(reason && {reason})};
      // Every row is bound to the bytes that this session left, so a later change refuses the whole patch.
      const patch = await publishPlan({
        ...(replace.length && {replace}), ...(add.length && {add}), ...(remove.length && {remove}),
      });
      return {patch, restored: patch.success === true ? restored : [], kept};
    },
  });
}
