// Match one display line against a RegExp query. A doubled escape in a literal
// (/pub\\(crate\\)/) is valid syntax that asks for a backslash, so its miss
// looks like proof that the source has no such line. A display may only widen:
// keep the written pattern, add its single-escape reading, and record when only
// that reading matched. Edits and counts never use this.
function linePattern(query) {
  if (!(query instanceof RegExp)) return null;
  const written = new RegExp(query.source, query.flags);
  const source = undoubledRegex(query.source);
  let single = null;
  if (source !== undefined) {
    try {
      single = new RegExp(source, query.flags);
    } catch {
      // The other reading is not a pattern; only the written one exists.
    }
  }
  const matches = (pattern, line) => {
    pattern.lastIndex = 0;
    return pattern.test(line);
  };
  return {
    widened: false,
    test(line) {
      if (matches(written, line)) return true;
      if (!single || !matches(single, line)) return false;
      this.widened = true;
      return true;
    },
  };
}
