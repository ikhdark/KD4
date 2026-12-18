function pinSourceRanges({check, draft, lines, batch}, key, requests) {
  // Check all preimages before producing any publishable range plan.
  // Nearby matches are advisory, never a substitute for a failed pin.
  check(typeof key === "string" && key && load(key) === undefined, "expected a new draft key");
  const conflicts = [];
  let index = 0;
  const pinned = draft(requests, 5, (path, hash, start, expected, replacement) => {
    const {text, offsets, info} = lines(path);
    check(typeof hash === "string" && /^[a-f0-9]{64}$/.test(hash) &&
      Number.isSafeInteger(start) && start > 0 &&
      Array.isArray(expected) && expected.length && Array.isArray(replacement),
      "expected [path,sha256,start,oldLines,newLines]");
    const copy = list => Array.from(list, line => {
      check(typeof line === "string" && !/[\r\n\0]/.test(line), "expected newline-free lines");
      return line;
    });
    const old = copy(expected), next = copy(replacement);
    check(Number.isSafeInteger(start + old.length), "invalid pinned range");
    const matches = at => at > 0 && at + old.length <= offsets.length &&
      old.every((line, i) => text.slice(offsets[at + i - 1], offsets[at + i])
        .replace(/\r?\n$/, "") === line);
    if (hash !== info.source_sha256) {
      conflicts.push({index, path, start, reason:"different revision", observed:info.source_sha256});
    } else if (!matches(start)) {
      const nearby = [];
      for (const delta of [-3, -2, -1, 1, 2, 3])
        if (matches(start + delta)) nearby.push(start + delta);
      conflicts.push({index, path, start, reason:"preimage mismatch", nearby});
    }
    index++;
    return [hash, start, old, next];
  });
  // Keep the original proposed hashes, even when the snapshot differs.
  const saved = pinned.map(([path, , ...request]) => [path, ...request]);
  if (conflicts.length) {
    check(load(key) === undefined, "draft key already taken");
    store(key, saved);
    return {conflicts, draft_key:key};
  }
  return {conflicts, ...batch.ranges(saved.map(([path, , start, old, next]) =>
    [path, start, start + old.length - 1, next]))};
}
