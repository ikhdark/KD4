// Literal edits of a file that also has range edits, as ranges of the same original.
// The native patch owner takes ranges or counted literals for one revision, not both.
// Every step that could change what the caller wrote refuses instead.

function literalSites(path, text, literals) {
  const sites = [];
  for (const {index, from, to, count} of literals) {
    const first = sites.length;
    for (let at = text.indexOf(from); at >= 0; at = text.indexOf(from, at + from.length)) {
      if (sites.length === 100000) throw new RangeError("too many replacement sites: " + path);
      sites.push({at, end: at + from.length, to, index});
    }
    if (sites.length - first !== count)
      throw new Error(`replace[${index}] literal count mismatch for ${path}: expected ${count}, ` +
        `found ${sites.length - first}` + (sites.length === first ? nearestLines(text, from) : ""));
  }
  sites.sort((a, b) => a.at - b.at);
  for (const [i, site] of sites.entries())
    if (i && site.at < sites[i - 1].end)
      throw new Error(`overlapping replacements: ${path} replace[${sites[i - 1].index}] and replace[${site.index}]`);
  return sites;
}

// `literals` are {index, from, to, count}; `ranges` are the caller's own {index, start, end, lines}.
// Returns [start, end, lines] rows in source order.
function literalRanges(path, hash, text, literals, ranges) {
  const check = (ok, message) => { if (!ok) throw new Error(message); };
  check(text.isWellFormed() && snapshotBytes(text) === hash, staleOriginal(path));
  const sites = literalSites(path, text, literals);
  const splice = (from, to, selected) => {
    let result = "", cursor = from;
    for (const site of selected) {
      result += text.slice(cursor, site.at) + site.to;
      cursor = site.end;
    }
    return result + text.slice(cursor, to);
  };
  const expected = splice(0, text.length, sites);
  const offsets = sourceLineOffsets(text, 250000);
  check(offsets, "line limit: " + path);
  const last = offsets.length - 1;
  const rows = [];
  for (let i = 0, line = 1; i < sites.length;) {
    while (offsets[line] <= sites[i].at) line++;
    const start = line, first = i;
    let end = line, body;
    for (;;) {
      while (i < sites.length && sites[i].at < offsets[end]) {
        while (offsets[end] < sites[i].end) end++;
        i++;
      }
      body = splice(offsets[start - 1], offsets[end], sites.slice(first, i));
      // An edit that removes a line end joins the next line, so it needs that line too.
      if (!body || body.endsWith("\n") || end === last) break;
      end++;
    }
    for (const range of ranges) {
      const overlaps = range.start === "after" ? range.end >= start && range.end < end
        : range.start <= end && range.end >= start;
      check(!overlaps, `overlapping edits: ${path} replace[${sites[first].index}] at lines ${start}:${end} overlaps ` +
        `update[${range.index}] ${range.start}:${range.end}; combine them against one original`);
    }
    if (start === 1 && text.startsWith("\uFEFF")) body = body.replace(/^\uFEFF/, "");
    rows.push([start, end, body ? body.replace(/\r?\n$/, "").split(/\r?\n/) : []]);
    line = end;
  }
  if (expected === text) return [];
  // Without a final newline, removing the last line beside another edit leaves it open
  // whether the text still ends in a newline.
  if (!text.endsWith("\n")) {
    const removed = rows.at(-1), own = ranges.find(({start, end, lines}) => start !== "after" && end === last && !lines.length);
    check(!(removed[1] === last && !removed[2].length && ranges.some(({end}) => end >= removed[0] - 1)) &&
      !(own && rows.some(([, end]) => end === own.start - 1)),
      "edits at the unterminated end of the file depend on each other: " + path + "; combine them into one update row");
  }
  // Ranges take line endings from the original lines; a literal keeps its own. Use ranges
  // only where both give the same text.
  let same = false;
  try {
    same = renderRangeUpdates(rows.map(row => [path, hash, ...row]), () => ({text, offsets}), check)[0].text === expected;
  } catch {
    // Unsupported line endings have no exact range form.
  }
  check(same, "replace rows change line endings that update rows cannot express: " + path +
    "; use one of the two forms for this file");
  return rows;
}
