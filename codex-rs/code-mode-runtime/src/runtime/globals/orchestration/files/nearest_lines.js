// Name the current lines closest to a literal that was not found. A hint, never a match:
// nothing is applied to these lines.
const nearestLineLimit = 6, nearestLineWidth = 200;

function nearestLines(source, literal) {
  const lines = source.split(/\r?\n/), wanted = literal.split(/\r?\n/);
  if (lines.length > 50000 || wanted.length > 2000) return "";
  const words = line => new Set(line.match(/[\p{L}\p{N}_$]+/gu));
  const positions = new Map();
  for (const [i, line] of lines.entries()) {
    const key = line.trim();
    if (!key) continue;
    const at = positions.get(key);
    if (!at) positions.set(key, [i]);
    else if (at.length < 64) at.push(i);
  }
  // Lines of the literal that still exist vote for where the whole literal would start,
  // by their length: a lone closing brace is no evidence.
  const votes = new Map();
  for (const [j, line] of wanted.entries())
    for (const i of positions.get(line.trim()) ?? [])
      votes.set(i - j, (votes.get(i - j) ?? 0) + Math.min(line.trim().length, 60));
  let start, best = 7;
  for (const [at, weight] of votes) if (weight > best || (weight === best && at < start)) { start = at; best = weight; }
  let differs;
  if (start !== undefined) {
    differs = wanted.findIndex((line, j) => line !== (lines[start + j] ?? ""));
    if (differs < 0) differs = 0;
  } else {
    // Otherwise take the line that shares the most word text with the literal's longest line.
    differs = wanted.reduce((longest, line, j) => line.trim().length > wanted[longest].trim().length ? j : longest, 0);
    const target = words(wanted[differs]);
    const total = [...target].reduce((sum, word) => sum + word.length, 0);
    if (!total) return "";
    let score = 0;
    for (const [i, line] of lines.entries()) {
      const present = words(line);
      let shared = 0;
      for (const word of target) if (present.has(word)) shared += word.length;
      const value = shared / total - Math.min(present.size, 1000) / 1e6;
      if (value > score) { score = value; start = i - differs; }
    }
    if (score < 0.5) return "; no similar current line";
  }
  const first = Math.min(Math.max(0, start + differs - 1), lines.length - 1);
  const shown = lines.slice(first, first + Math.min(nearestLineLimit, wanted.length + 2));
  return "; nothing was applied. Closest current lines" +
    (wanted.length > 1 ? " (line " + (differs + 1) + " of the literal differs first)" : "") + ":\n" +
    shown.map((line, i) => (first + i + 1) + " " + (line.length > nearestLineWidth
      ? line.slice(0, nearestLineWidth).toWellFormed() + "…" : line)).join("\n");
}
