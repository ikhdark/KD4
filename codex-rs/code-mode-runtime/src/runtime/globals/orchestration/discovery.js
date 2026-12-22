// Batch local lookups only. Every resolved call still passes native admission.
((resolve) => {
  Object.defineProperty(globalThis, "resolve_tools", {
    value: function resolve_tools(names) {
      if (!Array.isArray(names) || !names.length || names.length > 64)
        throw new TypeError("resolve_tools requires 1–64 exact names");
      const entries = new Map();
      const results = [];
      for (const name of names) {
        if (typeof name !== "string" || !name.trim())
          throw new TypeError("resolve_tools needs nonempty tool names");
        if (!entries.has(name)) entries.set(name, resolve(name, { diagnostic:true }));
        results.push(entries.get(name));
      }
      return results;
    },
  });
})(globalThis.resolve_tool);
