// Ask the host what earlier turns of this project did, instead of parsing their rollouts.
Object.defineProperty(globalThis, "project_history", {
  value: async function project_history(request = {}) {
    const ask = query => capability("inspect_files")({operation: "project_history", arguments: query});
    const found = await ask(request);
    const [only, second] = found.turns ?? [];
    // A single hit is what the query was for, so its second step follows here.
    if (!only?.thread || !only.turn || second || found.matched !== 1 || request.turn !== undefined) return found;
    const whole = await ask({thread: only.thread, turn: only.turn});
    // A turn too large to deliver comes as the receipt of its retained copy.
    return {...found, turns: [{...only, ...(whole.turns?.[0] ?? whole)}]};
  },
});