// The printed form of a published plan: the outcome, what needs attention and every change with its lines.
const planDisplayBudget = 32768;
const planContextLines = 2;
const planNotCompared = "not compared with the planned text: ";

// One unified diff of two texts. Line endings are compared as LF.
function unifiedChanges(before, after) {
  const [left, right] = [before, after].map(text => text.replaceAll("\r\n", "\n"));
  const lines = left.match(/[^\n]*\n|[^\n]+$/g) ?? [];
  const signed = (sign, text) => (text.match(/[^\n]*\n|[^\n]+$/g) ?? [])
    .map(line => sign + (line.endsWith("\n") ? line : line + "\n\\ No newline at end of file\n")).join("");
  const context = (from, to) => signed(" ", lines.slice(from - 1, to).join(""));
  const groups = [];
  for (const hunk of lineChanges(left, right)) {
    const last = groups.at(-1), previous = last?.at(-1).before;
    if (last && hunk.before.start - previous.start - previous.count <= 2 * planContextLines) last.push(hunk);
    else groups.push([hunk]);
  }
  return groups.map(group => {
    const first = group[0], final = group.at(-1);
    const start = Math.max(1, first.before.start - planContextLines);
    const end = Math.min(lines.length, final.before.start + final.before.count - 1 + planContextLines);
    const shift = first.after.start - first.before.start;
    const grown = group.reduce((sum, {before, after}) => sum + after.count - before.count, 0);
    let body = "", next = start;
    for (const {before, after} of group) {
      body += context(next, before.start - 1) + signed("-", before.text) + signed("+", after.text);
      next = before.start + before.count;
    }
    const count = end - start + 1;
    return `@@ -${count ? start : start - 1},${count} +${count + grown ? start + shift : start + shift - 1},${count + grown} @@\n` +
      body + context(next, end);
  });
}

// A refusal in the words of the patch owner, which already name the file and its current lines.
function renderRefusedPlan(patch) {
  if (!wroteNothing(patch) || typeof patch.text !== "string") return patch;
  const {draft_key, reconciliation, draft_error, diagnostics} = patch;
  return `patch ${patch.outcome}, nothing was written: ${patch.text}\n` + JSON.stringify({
    ...(diagnostics?.length && {diagnostics}), ...(draft_key && {draft_key}), ...(draft_error && {draft_error}),
    ...(reconciliation?.conflicts.length && {conflicts:reconciliation.conflicts}),
  });
}

// `changes` are {path, before, after} texts, with null for a file that does not exist on that side.
function renderPlanResult({patch, review, exact_postimages, adjusted, changed_since_read, changes}) {
  const notes = [];
  if (adjusted.length) notes.push("line endings of from and to were matched to the file: " + adjusted.join(", "));
  if (changed_since_read?.length)
    notes.push("read by this cell and changed since by someone else: " + changed_since_read.join(", "));
  const diagnostics = patch.diagnostics?.length ? "\n" + JSON.stringify({diagnostics: patch.diagnostics}) : "";
  const head = `patch ${patch.outcome}` + (exact_postimages ? "; every file holds the planned text"
    : "; " + planNotCompared + (review.reason ?? "no reason given"));
  let remaining = planDisplayBudget;
  const hidden = [];
  const files = exact_postimages ? changes.map(({path, before, after}) => {
    const count = text => text === "" ? 0 : text.split("\n").length - (text.endsWith("\n") ? 1 : 0);
    const lines = text => count(text) === 1 ? "1 line" : count(text) + " lines";
    if (before === null) return `${path}: created, ${lines(after)}`;
    if (after === null) return `${path}: removed, ${lines(before)}`;
    let body = "";
    for (const hunk of unifiedChanges(before, after)) {
      if (hunk.length > remaining) { hidden.push(path + " " + hunk.slice(0, hunk.indexOf("\n"))); continue; }
      remaining -= hunk.length;
      body += hunk;
    }
    return path + "\n" + (body || "only line endings or hidden places differ");
  }) : [];
  if (hidden.length) notes.push("changes too long to print: " + hidden.slice(0, 32).join("; ") +
    (hidden.length > 32 ? ` and ${hidden.length - 32} more` : ""));
  return [head, ...notes, ...files].map(part => part.trimEnd()).join("\n") + diagnostics;
}