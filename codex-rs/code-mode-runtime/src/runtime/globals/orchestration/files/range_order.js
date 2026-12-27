// Edit and guard rows in one plan, their replacement lines and their order, shared by the
// builder, previews and source drafts.
const planRowLimit = 256;

// Replacement text as newline-free lines. A string splits at its LF or CRLF line ends. An
// array holds one line per element: a line break inside one is as likely a missing escape in
// code as a second line, so it is refused. One final line end closes the last line; it does
// not add a blank one. "" between two lines is one blank line. For a range it could also
// mean a deletion, so there it is refused.
function replacementLines(value, field, inserting = false) {
  if (value === "" && inserting) return [""];
  if (value === "")
    throw new TypeError(`${field} is an empty string; use [""] for one blank line or [] to delete a range`);
  const whole = typeof value === "string";
  if (!whole && !Array.isArray(value))
    throw new TypeError(field + " requires replacement lines: an array of lines or a multi-line string");
  let closed = 0;
  const parts = Array.from(whole ? [value] : value, (part, index) => {
    const name = whole ? field : `${field}[${index}]`;
    if (typeof part !== "string") throw new TypeError(name + " must be a string");
    const invalid = /\r(?!\n)|\0/.exec(part);
    if (invalid)
      throw new TypeError(`${name} contains ${JSON.stringify(invalid[0])}; expected LF or CRLF line ends without NUL`);
    if (!whole && /\n(?!$)/.test(part))
      throw new TypeError(name + " contains a line break; use one element per line, or \\\\n where the file needs a backslash and an n");
    if (part.endsWith("\n")) closed++;
    return part;
  });
  // ["a\n", "b"] can mean two lines or a blank line between them.
  if (closed && closed !== parts.length)
    throw new TypeError(field + " has elements with and without a final newline; end all of them with one, or none");
  return parts.flatMap(part => (closed ? part.replace(/\r?\n$/, "") : part).split(/\r?\n/));
}

// Publication order of original-coordinate edits, as caller indexes. Each source
// snapshot or publication hunk keeps its own slots; inside it edits sort by original
// position. Equal-gap insertions consume nothing, keep the caller's order and precede
// a replacement of the next line. Only a real overlap conflicts.
function rangeOrder(update, groupFor, draft) {
  const groups = new Map();
  for (const [index, edit] of update.entries()) {
    const key = groupFor(edit);
    const slots = groups.get(key);
    if (slots) slots.push(index);
    else groups.set(key, [index]);
  }
  const gap = index => {
    const [, , start, end] = update[index];
    return start === "after" ? end : start - 1;
  };
  const order = [];
  for (const slots of groups.values()) {
    const sorted = [...slots].sort((a, b) => gap(a) - gap(b) || update[a][3] - update[b][3]);
    for (const [at, index] of sorted.entries()) {
      order[slots[at]] = index;
      if (at === 0 || gap(index) >= update[sorted[at - 1]][3]) continue;
      const later = Math.max(index, sorted[at - 1]), earlier = Math.min(index, sorted[at - 1]);
      const row = n => "update[" + n + "] " + update[n][2] + ":" + update[n][3];
      const error = new Error("overlapping ranges: " + update[later][0] + " " + row(later) + " overlaps " +
        row(earlier) + "; combine the conflicting edits against one original before publication");
      // Only copied tuples, never caller accessors or an automatic replay.
      error.evidence = {kind:"range_order", index:later, previous:earlier, draft:draft()};
      throw error;
    }
  }
  return order;
}
