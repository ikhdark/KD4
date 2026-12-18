function registerSourceWindows(windows, remaining, window) {
  // Do not union requests for validation: each original selection
  // must fit the budget and retain its own end/clipping evidence.
  if (windows.length > 1 && remaining >= 8 * 1024 * 1024 - 256 * 1024) {
    const spans = [], selections = [];
    const byPath = new Map();
    for (const [index, row] of windows.entries()) {
      if (!byPath.has(row.path)) byPath.set(row.path, []);
      byPath.get(row.path).push({index, row});
    }
    for (const group of byPath.values()) {
      let span;
      for (const {index, row} of group.sort((a,b) => a.row.start - b.row.start)) {
        if (!span || row.start > span.end + 1) {
          span = {path:row.path, start:row.start, end:row.end};
          spans.push(span);
        } else span.end = Math.max(span.end, row.end);
        selections[index] = {span_index:spans.length - 1, start:row.start, end:row.end,
          ...(row.clamped && {requested_end:row.requested_end, clamped:true, selection_complete:false})};
      }
    }
    if (spans.length < windows.length) registerCommandEvidence.windowDisplay(windows, {
      selections, spans:spans.map(s => window(s.path, s.start, s.end)),
    });
  }
}
