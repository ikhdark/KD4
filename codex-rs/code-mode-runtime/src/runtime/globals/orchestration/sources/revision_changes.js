// Print what changed in a live file between two full reads of one session.
// The rows stay complete and unmarked. Nothing here claims that the model still has
// the earlier text, and no note is not proof that a file is unchanged.
const changeNoteBudget = 8192, changeNoteFileBudget = 4096;
// With less room left than this, a file gets its line numbers and no excerpt.
const changeNoteMinExcerpt = 512;
const changeNoteRangeLimit = 12, changeNoteNameLimit = 32;
const earlierTextUnavailable = "differences unavailable: the earlier text is no longer kept";
const onlyLineEndings = "only line endings differ";
// Shell commands often write a file back with other line endings. That is one fact, not
// a change of every line. A text without any line break has no style to compare.
function lineEndingChange(before, after) {
  const style = text => {
    const breaks = text.split("\n").length - 1, windows = text.split("\r\n").length - 1;
    return breaks === 0 ? undefined : windows === 0 ? "LF" : windows === breaks ? "CRLF" : "mixed";
  };
  const from = style(before), to = style(after);
  return from && to && from !== to ? ", line endings changed from " + from + " to " + to : "";
}
function hiddenChanges(ranges, omitted) {
  return "not fully shown: changes at current lines " + ranges.join(", ") + (omitted ? " and " + omitted + " more places" : "");
}
function unlistedChanges(paths) {
  const rest = paths.length - changeNoteNameLimit;
  return "also changed, differences not shown: " + paths.slice(0, changeNoteNameLimit).join(", ") + (rest > 0 ? " and " + rest + " more files" : "");
}

function fileRevisionKey(environment, uri, sha256) {
  return JSON.stringify([environment, uri, sha256]);
}

// Lines that occur once on both sides, in an order both sides share.
function commonAnchors(left, right, a, aEnd, b, bEnd) {
  const index = (lines, start, end) => {
    const found = new Map();
    for (let i = start; i < end; i++) found.set(lines[i], found.has(lines[i]) ? -1 : i);
    return found;
  };
  const other = index(right, b, bEnd), tails = [];
  for (const [line, x] of index(left, a, aEnd)) {
    const y = other.get(line);
    if (x < 0 || y === undefined || y < 0) continue;
    let low = 0, high = tails.length;
    while (low < high) {
      const middle = (low + high) >> 1;
      if (tails[middle].y < y) low = middle + 1;
      else high = middle;
    }
    tails[low] = {x, y, previous: tails[low - 1]};
  }
  const anchors = [];
  for (let at = tails.at(-1); at; at = at.previous) anchors.push(at);
  return anchors.reverse();
}

// Paired hunks of two exact texts. Whatever is not matched line for line is part of a hunk.
function lineChanges(before, after) {
  const split = text => text.match(/[^\n]*\n|[^\n]+$/g) ?? [];
  const left = split(before), right = split(after), hunks = [];
  const side = (lines, start, end) => ({start: start + 1, count: end - start, text: lines.slice(start, end).join("")});
  const compare = (a, aEnd, b, bEnd, depth) => {
    while (a < aEnd && b < bEnd && left[a] === right[b]) { a++; b++; }
    while (a < aEnd && b < bEnd && left[aEnd - 1] === right[bEnd - 1]) { aEnd--; bEnd--; }
    if (a === aEnd && b === bEnd) return;
    const anchors = a < aEnd && b < bEnd && depth < 64 ? commonAnchors(left, right, a, aEnd, b, bEnd) : [];
    if (!anchors.length) {
      hunks.push({before: side(left, a, aEnd), after: side(right, b, bEnd)});
      return;
    }
    for (const {x, y} of anchors) {
      compare(a, x, b, y, depth + 1);
      a = x + 1;
      b = y + 1;
    }
    compare(a, aEnd, b, bEnd, depth + 1);
  };
  compare(0, left.length, 0, right.length, 0);
  return hunks;
}

function installRevisionChanges() {
  const digest = value => typeof value === "string" && /^[a-f0-9]{64}$/.test(value);
  const lastRead = (environment, uri) => JSON.stringify(["last_read", environment, uri]);

  // The session's own exact edit of a revision it read is no news. An edit of any other
  // revision leaves the last read in place, so the next full read shows what was there.
  // A file this session created or deleted has no earlier text left to compare with.
  registerCommandEvidence.rememberOwnEdits = patch => {
    if (typeof patch?.environment_id !== "string" || !Array.isArray(patch.manifest)) return;
    for (const {path, outcome, rolled_back, before, after} of patch.manifest) {
      if (outcome !== PatchOutcome.Committed || rolled_back !== false) continue;
      const key = lastRead(patch.environment_id, path);
      if (!digest(before?.sha256) || !digest(after?.sha256)) sessionFact(key, null);
      else if (sessionFact(key) === before.sha256) sessionFact(key, after.sha256);
    }
  };

  const describe = (row, previous, remaining) => {
    const {environment_id, canonical_uri, source_sha256} = row.value.initial;
    let title = row.path + " @" + previous.slice(0, 12) + " to @" + source_sha256.slice(0, 12);
    const before = snapshotBytes(fileRevisionKey(environment_id, canonical_uri, previous), previous, true);
    if (typeof before !== "string") return title + "\n" + earlierTextUnavailable;
    const after = full_read_text(row);
    title += lineEndingChange(before, after);
    const hunks = lineChanges(...[before, after].map(text => text.replaceAll("\r\n", "\n")));
    if (!hunks.length) return title + "\n" + onlyLineEndings;
    const allowance = Math.min(remaining, changeNoteFileBudget);
    const first = allowance >= changeNoteMinExcerpt
      ? reviewPages(hunks, () => ({sections: 128, remaining: allowance}), true).next().value : {page: "", count: 0, more: true};
    // A page can end inside its last hunk, so that hunk counts as not shown.
    const rest = first.more ? hunks.slice(Math.max(0, first.count - 1)) : [];
    return title + "\n" + first.page + (rest.length ? (first.page && !first.page.endsWith("\n") ? "\n" : "") +
      hiddenChanges(rest.slice(0, changeNoteRangeLimit).map(({after}) => after.count
        ? after.start + "-" + (after.start + after.count - 1) : "after " + (after.start - 1)),
      Math.max(0, rest.length - changeNoteRangeLimit)) : "");
  };

  // Call before the new texts are kept: keeping them can evict the earlier ones.
  return rows => {
    const notes = [], unlisted = [], seen = new Set();
    let remaining = changeNoteBudget;
    for (const row of rows) {
      const read = row.value?.initial;
      if (!row.file_complete || !read || read.git_source || read.module_resolution || seen.has(row.path) ||
          typeof read.environment_id !== "string" || !read.canonical_uri || !digest(read.source_sha256) ||
          !hasOriginalUtf8(read, read.source_sha256)) continue;
      seen.add(row.path);
      const previous = sessionFact(lastRead(read.environment_id, read.canonical_uri), read.source_sha256);
      if (previous === undefined || previous === read.source_sha256) continue;
      // Titles and line numbers count too: a branch switch can change hundreds of files.
      if (remaining <= 0) { unlisted.push(row.path); continue; }
      const note = describe(row, previous, remaining).trimEnd();
      remaining -= note.length;
      notes.push(note);
    }
    if (unlisted.length) notes.push(unlistedChanges(unlisted));
    if (notes.length) text(statuses.SourceChangesNotice + "\n" + notes.join("\n"));
  };
}
