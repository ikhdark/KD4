// Ask the host what earlier turns of this project did, instead of parsing their rollouts.
Object.defineProperty(globalThis, "project_history", {
  value: async function project_history(request = {}) {
    return await capability("inspect_files")({operation: "project_history", arguments: request});
  },
});
