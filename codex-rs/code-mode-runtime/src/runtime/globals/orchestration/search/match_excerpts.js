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
  // Group by start as the literal classifier scans by end. This bounds
  // retained span metadata by unique positions even with 64 literal IDs.
  const capture = () => {
    const offsets = new Map();
    return { offsets, record(from, to) {
      const existing = offsets.get(from);
      if (existing) {
        existing.to = Math.max(existing.to, to);
        ++existing.matches;
      } else offsets.set(from, {to, matches: 1});
    } };
  };
  // Returns display rows, or undefined when rg reported no usable offsets.
  const rows = (line, text, submatches, literalOffsets) => {
    const spans = [];
    const append = (from, to, matches) => {
      let start = Math.min(text.length, Math.max(0, from - context));
      let end = Math.min(text.length, Math.min(to, from + maxMatch) + context);
      if (splitsPair(text, start)) --start;
      if (splitsPair(text, end)) ++end;
      const last = spans[spans.length - 1];
      if (last && start <= last.end) {
        last.end = Math.max(last.end, end);
        last.matches += matches;
      } else {
        spans.push({ start, end, matches });
      }
    };
    if (literalOffsets) {
      for (const [from, {to, matches}] of [...literalOffsets].sort((a, b) => a[0] - b[0]))
        append(from, to, matches);
    } else {
      if (!Array.isArray(submatches) || !submatches.length) return undefined;
      const hits = walker(text);
      for (const hit of submatches) {
        const from = hits.indexOf(hit.start), to = hits.indexOf(hit.end);
        if (from === undefined || to === undefined) {
          summary.omitted += submatches.length;
          return undefined;
        }
        append(from, to, 1);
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
  return { capture, rows, summary };
}
