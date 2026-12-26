// Bounded text around every match, for bundles whose lines hold many matches.
function createMatchExcerpts(context) {
  // Bound the whole search, not each file. A long match keeps its beginning.
  const maxMatch = 400;
  let units = 128 * 1024, windows = 200;
  const summary = { context, shown: 0, omitted: 0 };
  // rg counts UTF-8 bytes and JavaScript counts UTF-16 units. Requests only
  // move forward, so one pass converts all offsets of a line.
  const walker = text => {
    let at = 0, offset = 0;
    const step = () => {
      const cp = text.codePointAt(at);
      offset += cp < 128 ? 1 : cp < 2048 ? 2 : cp < 65536 ? 3 : 4;
      at += cp > 65535 ? 2 : 1;
    };
    return {
      indexOf(target) {
        while (at < text.length && offset < target) step();
        return offset === target || at === text.length ? at : undefined;
      },
      bytesAt(index) {
        while (at < index) step();
        return offset;
      },
    };
  };
  const splitsPair = (text, at) => at > 0 && at < text.length &&
    /[\uDC00-\uDFFF]/.test(text[at]) && /[\uD800-\uDBFF]/.test(text[at - 1]);
  // Returns display rows, or undefined when rg reported no usable offsets.
  const rows = (line, text, submatches) => {
    if (!Array.isArray(submatches) || !submatches.length) return undefined;
    const hits = walker(text), spans = [];
    for (const hit of submatches) {
      const from = hits.indexOf(hit.start), to = hits.indexOf(hit.end);
      if (from === undefined || to === undefined) return undefined;
      let start = Math.max(0, from - context);
      let end = Math.min(text.length, Math.min(to, from + maxMatch) + context);
      if (splitsPair(text, start)) --start;
      if (splitsPair(text, end)) ++end;
      const last = spans[spans.length - 1];
      if (last && start <= last.end) {
        last.end = Math.max(last.end, end);
        ++last.matches;
      } else {
        spans.push({ start, end, matches: 1 });
      }
    }
    const edges = walker(text), shown = [];
    for (const { start, end, matches } of spans) {
      if (!windows || end - start > units) {
        summary.omitted += matches;
        continue;
      }
      --windows;
      units -= end - start;
      summary.shown += matches;
      shown.push({
        line,
        text: (start ? "…" : "") + text.slice(start, end) + (end < text.length ? "…" : ""),
        matches,
        ...(start || end < text.length ? { truncated: true,
          line_byte_start: edges.bytesAt(start), line_byte_end: edges.bytesAt(end) } : {}),
      });
    }
    return shown;
  };
  return { rows, summary };
}
