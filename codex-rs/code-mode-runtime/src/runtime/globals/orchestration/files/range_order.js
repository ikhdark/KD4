// Original-coordinate order within one source snapshot or publication hunk.
// Equal-gap insertions consume nothing and keep the caller's order.
function requireRangeOrder(update, groupFor, draft) {
  const last = new Map();
  for (const [index, edit] of update.entries()) {
    const [path, , start, end] = edit;
    const key = groupFor(edit);
    const previous = last.get(key);
    if (previous !== undefined && (start === "after" ? end : start - 1) < update[previous][3]) {
      const [, , priorStart, priorEnd] = update[previous];
      const reversed = end <= (priorStart === "after" ? priorEnd : priorStart - 1);
      const error = new Error((reversed ? "out-of-order" : "overlapping") + " ranges: " + path +
        " update[" + index + "] " + start + ":" + end + " follows update[" + previous + "] " +
        priorStart + ":" + priorEnd + (reversed ? "; order disjoint edits by original position"
          : "; combine the conflicting edits against one original before publication"));
      // Only copied tuples, never caller accessors or an automatic replay.
      error.evidence = {kind:"range_order", index, previous, draft:draft()};
      throw error;
    }
    last.set(key, index);
  }
}
