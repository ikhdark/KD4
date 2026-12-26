// Build independently bounded context and change views of verified native hunks.
function createHunkViews() {
  const reviewBudget = () => ({sections:128, remaining:32768});
  const hunkHeader = /^@@ -(\d+)(?:,(\d+))? \+(\d+)(?:,(\d+))? @@$/;
  const sectionList = budget => {
    const sections = [];
    let omitted = 0;
    const append = (before, after) => {
      if (!budget.sections) { omitted++; return false; }
      budget.sections--;
      const size = before.text.length + after.text.length;
      const include = size <= budget.remaining;
      if (include) budget.remaining -= size;
      const side = ({start, count, text}) => ({start, count, ...(include && {text})});
      sections.push({before:side(before), after:side(after), text_included:include});
      return include;
    };
    return {
      append,
      finish: () => ({complete:!omitted && sections.every(s => s.text_included), omitted, sections}),
    };
  };
  return {reviewBudget, hunkHeader, sectionList};
}

function installPatchHunks({hunkHeader, sectionList}) {
  // Use the mutation owner's paired hunk coordinates. Matching equal-looking
  // lines here could move a change to the wrong occurrence in repeated code.
  const reviewCursor = content => {
    let line = 1, offset = 0;
    const advance = target => {
      if (target < line) throw new Error("unordered native patch sections");
      while (line < target) {
        if (offset >= content.length) throw new Error("patch section exceeds snapshot");
        const next = content.indexOf("\n", offset);
        offset = next < 0 ? content.length : next + 1;
        line++;
      }
      return offset;
    };
    return {
      take(start, count) {
        // Unified diffs name the preceding line for a zero-length side.
        const previous = offset;
        if (!count) start++;
        const first = advance(start);
        const end = advance(start + count);
        return { gap: content.slice(previous, first), start, count, text: content.slice(first, end) };
      },
      rest: () => content.slice(offset),
    };
  };
  // Index exact LF-framed windows in both whole snapshots, including unchanged
  // regions. Repeated windows cannot establish a unique relocation.
  const preservationMap = (original, current, sections) => {
    const width = 8;
    if (!sections.some(s => s.before.count >= width) ||
        !sections.some(s => s.after.count >= width)) return;
    if (original.length + current.length > 1024 * 1024)
      return {unavailable:"snapshot size; review both sides"};
    const unique = content => {
      const lines = content.match(/[^\n]*\n|[^\n]+$/g) ?? [];
      const windows = new Map();
      if (lines.length > 50000) return;
      for (let i = 0; i + width <= lines.length; ++i) {
        const key = lines.slice(i, i + width).join("");
        windows.set(key, windows.has(key) ? 0 : i + 1);
      }
      return windows;
    };
    const left = unique(original), right = unique(current);
    if (!left || !right) return {unavailable:"line limit; review both sides"};
    const added = new Set(), removed = new Set();
    for (const {after} of sections)
      for (let i = after.start; i + width <= after.start + after.count; i++) added.add(i);
    for (const {before} of sections)
      for (let i = before.start; i + width <= before.start + before.count; i++)
        removed.add(i);
    const blocks = [];
    for (const [key, after] of right) {
      const before = left.get(key);
      if (!added.has(after) || !removed.has(before) || before === after) continue;
      const last = blocks.at(-1);
      if (last && last.after + last.lines >= after &&
          last.before - last.after === before - after) {
        last.lines = after - last.after + width;
      } else {
        if (blocks.length >= 128) return {unavailable:"block limit; review both sides"};
        blocks.push({before, after, lines:width});
      }
    }
    const relocated = blocks;
    if (relocated.length)
      return {relocated, review:"Identical lines only; check scope, ordering and behavior."};
  };
  const reviewSections = (change, original, current, budget, edits = false) => {
    const left = reviewCursor(original), right = reviewCursor(current);
    const result = sectionList(budget);
    // Retain changes excluded by the shared display budget. This is snapshot
    // evidence only; never promote a partial preview to a complete one.
    const captured = [];
    const append = (before, after) => {
      if (before.gap !== after.gap || before.text === after.text)
        throw new Error("native patch coordinates do not cover the observed changes");
      const visible = result.append(before, after);
      if (edits) captured.push({before, after, visible});
    };
    if (change.kind === PatchChangeKind.Delete) {
      if (original) {
        let count = original.endsWith("\n") ? 0 : 1;
        for (const _ of original.matchAll(/\n/g)) count++;
        append(left.take(1, count), right.take(0, 0));
      }
    } else if (change.move_path && original === current) {
      // A pure rename has no content hunks.
    } else if (change.kind === PatchChangeKind.Add) {
      if (current) {
        let count = current.endsWith("\n") ? 0 : 1;
        for (const _ of current.matchAll(/\n/g)) count++;
        append(left.take(0, 0), right.take(1, count));
      }
    } else {
      if (change.diff_format !== "hunk_headers" || change.diff_complete !== true ||
          !change.unified_diff?.endsWith("\n"))
        return {complete:false, reason:"missing or truncated native hunk headers", sections:[]};
      for (const header of change.unified_diff.slice(0, -1).split("\n")) {
        const match = hunkHeader.exec(header);
        if (!match) throw new Error("invalid native patch coordinates");
        append(left.take(Number(match[1]), Number(match[2] ?? 1)),
          right.take(Number(match[3]), Number(match[4] ?? 1)));
      }
      if (left.rest() !== right.rest()) throw new Error("uncovered change after native patch sections");
    }
    const view = result.finish();
    if (edits) {
      const side = ({start, count, text}) => ({start, count, text});
      if (!view.complete) {
        view.remaining = captured.filter(s => !s.visible)
          .map(({before, after}) => ({before:side(before), after:side(after)}));
      }
      if (change.kind === PatchChangeKind.Update) {
        const preservation = preservationMap(original, current, captured);
        if (preservation) view.preservation = preservation;
      }
      // Bind only after all fields are final: the display and store recipes
      // intentionally opt out when a caller modifies the view.
      if (!view.complete) registerCommandEvidence.boundReviewDisplay(view);
    }
    return view;
  };

  registerCommandEvidence.installReviewDisplay((file, changed) => {
    // A paged review and a complete change preview both replace context
    // for display only. Never interleave partial bodies with ordered pages.
    const {sections, ...summary} = file;
    const missing = sections.filter(s => !s.text_included)
      .map(({before, after}) => [before.start, before.count, after.start, after.count]);
    return {...summary, changed_complete:changed.complete,
      ...(changed.complete ? {changed_sections:changed.sections} : {edit_count:changed.sections.length + changed.omitted}),
      ...(missing.length && {missing_ranges:"[before start,count,after start,count]", missing_context:missing})};
  });
  return reviewSections;
}
