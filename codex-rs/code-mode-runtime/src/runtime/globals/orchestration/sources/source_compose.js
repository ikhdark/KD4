// Assemble reordered source blocks against one original revision. Keep the
// join evidence separate from the publication plan: selected lines can be
// byte-identical and still be in the wrong scope.
function composeSource({check, window, lines, batch}, path, start, end, parts) {
  window(path, start, end);
  check(Array.isArray(parts) && parts.length > 0 && parts.length <= 64,
    "expected 1–64 composition parts");
  const {text, offsets} = lines(path);
  const source = n => n < 1 || n >= offsets.length ? null :
    text.slice(offsets[n - 1], offsets[n]).replace(/\r?\n$/, "");
  const output = [], blocks = [];
  let remaining = 8 * 1024 * 1024;
  for (const part of parts) {
    let body = part;
    if (typeof part !== "string") {
      check(Array.isArray(part) && (part.length === 2 || part.length === 3),
        "expected text or [first,last,transform?]");
      const [first, last, transform] = part;
      const block = window(path, first, last);
      check(first >= start && last <= end &&
        blocks.every(b => last < b.first || first > b.last),
        "overlapping or out-of-span donor: " + path + ":" + first + "-" + last);
      body = block.text.replace(/\r?\n$/, "");
      if (first === 1) body = body.replace(/^\uFEFF/, "");
      if (part.length === 3) {
        check(typeof transform === "function", "expected a synchronous block transform");
        body = transform(body);
      }
      blocks.push({first, last, index:output.length, transformed:part.length === 3});
    }
    check(typeof body === "string" && !/\r(?!\n)/.test(body), "expected LF or CRLF text");
    remaining -= body.length + 1;
    check(remaining >= 0, "composition exceeds 8 Mi UTF-16 units");
    for (const line of body.split(/\r?\n/)) output.push(line);
    if (typeof part !== "string") blocks.at(-1).limit = output.length;
  }
  check(blocks.length, "expected at least one original block");
  const preview = batch.previewRanges([[path, start, end, output]]);
  // Coordinates refer to the untrimmed replacement, even if previewRanges
  // trims matching edges from its guarded plan.
  const joins = blocks.map(({first, last, index, limit, transformed}) => ({
    original:[first, last], draft:[start + index, start + limit - 1], transformed,
    outside:[source(first - 1), source(last + 1)],
    opening:[index ? output[index - 1] : source(start - 1), output[index]],
    closing:[output[limit - 1], limit < output.length ? output[limit] : source(end + 1)],
  }));
  const unused = [];
  let next = start;
  for (const {first, last} of blocks.sort((a, b) => a.first - b.first)) {
    if (first > next) unused.push([next, first - 1]);
    next = last + 1;
  }
  if (next <= end) unused.push([next, end]);
  return {...preview, joins, unused};
}
