// Completes the rows of a plan before anything is checked or written: every accepted row form becomes
// one tuple, a missing hash becomes the revision that this session read, and originals come along.
const SeenFact = "seen";
const seenRevision = uri => JSON.stringify([SeenFact, uri]);
const shownAroundRange = 12;
const maxRefusalText = 6000;

function installPlanRows({patchPath, patchHash, fileOptions, publishedPathKey, originals}) {
  const hashPrefix = value => typeof value === "string" && /^[a-f0-9]{12,64}$/i.test(value);
  const hashOf = row => row.source_sha256 ?? row.hash ?? row.sha256;
  const hashNames = ["source_sha256", "hash", "sha256"];
  const objectRow = (row, kind, fields) => row !== null && typeof row === "object" && !Array.isArray(row) &&
    !!fileOptions(kind, row, ["path", ...hashNames, ...fields]);
  // A tuple keeps its meaning. Only a form that can mean one thing is completed.
  const forms = {
    update(row) {
      if (objectRow(row, "update", ["start", "end", "after", "lines"])) {
        const {path, start, end, after, lines} = row;
        return after === undefined ? [path, hashOf(row), start, end, lines] : [path, hashOf(row), "after", after, lines];
      }
      return Array.isArray(row) && row.length === 4 && (row[1] === "after" || typeof row[1] === "number")
        ? [row[0], undefined, ...row.slice(1)] : row;
    },
    replace(row) {
      if (objectRow(row, "replace", ["from", "to", "count"]))
        return [row.path, hashOf(row), row.from, row.to, row.count ?? 1];
      if (!Array.isArray(row)) return row;
      return row.length === 3 || (row.length === 4 && typeof row[3] === "number" && !hashPrefix(row[1]))
        ? [row[0], undefined, ...row.slice(1)] : row;
    },
    add: row => objectRow(row, "add", ["content", "lines"]) ? [row.path, row.content ?? row.lines] : row,
    remove: row => objectRow(row, "remove", []) ? [row.path, hashOf(row)] : typeof row === "string" ? [row, undefined] :
      Array.isArray(row) && row.length === 1 ? [row[0], undefined] : row,
  };
  forms.guard = forms.remove;
  const kinds = ["update", "replace", "add", "remove", "guard"];

  const keyOf = path => publishedPathKey(path) ?? path.replaceAll("\\", "/").replace(/^(\.\/)+/, "");
  const numbered = (text, start, end) => {
    const lines = text.split(/\r?\n/);
    const first = Math.max(1, start - shownAroundRange), last = Math.min(lines.length, end + shownAroundRange);
    return lines.slice(first - 1, last).map((line, i) => `${first + i} ${line}`).join("\n").slice(0, maxRefusalText).toWellFormed();
  };
  const countOf = (text, needle) => text.split(needle).length - 1;
  // The file decides how a line ends. Only a literal that is not there as written is converted.
  const withFileLineEnds = (text, from, to, count) => {
    if (!/\n/.test(from) || text.includes(from)) return;
    const convert = from.includes("\r\n") ? value => value.replaceAll("\r\n", "\n") : value => value.replace(/\r?\n/g, "\r\n");
    return countOf(text, convert(from)) === count ? [convert(from), convert(to)] : undefined;
  };

  return async function completePlan(options, before) {
    const given = fileOptions("apply_patch_plan", options, kinds);
    const plan = {};
    for (const kind of kinds) {
      const rows = given[kind] ?? [];
      if (!Array.isArray(rows)) throw new TypeError("expected arrays of edit and guard rows");
      plan[kind] = Array.from(rows, forms[kind]);
    }
    const passed = before === undefined ? [] : Array.isArray(before) ? before : [before];
    const texts = new Map(), known = new Map();
    const remember = (path, row) => {
      const initial = row?.value?.initial;
      if (!row?.file_complete || !initial || initial.git_source || initial.module_resolution) return;
      const key = keyOf(path);
      if (!known.has(key)) known.set(key, []);
      known.get(key).push(row);
    };
    for (const row of passed) remember(row?.path ?? "", row);
    for (const {row, path, relative} of originals.values())
      for (const name of new Set([row.path, path, relative])) if (typeof name === "string") remember(name, row);
    const rowFor = (path, hash) => known.get(keyOf(path))?.find(row =>
      hash === undefined || row.value.initial.source_sha256.startsWith(hash.toLowerCase()));

    const named = ["update", "replace", "remove", "guard"].flatMap(kind =>
      plan[kind].map((row, index) => ({kind, index, row})));
    const wanted = named.filter(({row}) => Array.isArray(row) && patchPath(row[0]) &&
      (row[1] === undefined || hashPrefix(row[1])));
    // A hash that no row at hand carries, and every row without one, needs the file as it is now.
    const missing = [...new Set(wanted.filter(({row}) => row[1] === undefined || !rowFor(row[0], row[1]))
      .map(({row}) => row[0]))];
    const current = new Map(), seen = new Map();
    for (let at = 0; at < missing.length; at += readFilePathLimit) {
      for (const row of await readFilesQuietly(missing.slice(at, at + readFilePathLimit))) {
        current.set(row.path, row);
        const uri = row.value?.initial?.canonical_uri;
        if (uri) seen.set(row.path, sessionFact(seenRevision(uri)));
        remember(row.path, row);
      }
    }
    const textOf = row => {
      if (!texts.has(row)) texts.set(row, full_read_text(row));
      return texts.get(row);
    };
    const refuse = (where, path, live, reason, start, end) => {
      const initial = live.value.initial;
      throw new Error(`${where} for ${path}: ${reason} Nothing was written. Current revision ${initial.source_sha256}` +
        (start === undefined ? "" : ", current lines:\n" + numbered(textOf(live), start, end)));
    };
    const adjusted = new Set();
    for (const {kind, index, row} of wanted) {
      const where = `${kind}[${index}]`, [path] = row;
      const live = current.get(path);
      if (row[1] === undefined) {
        if (!live?.file_complete) {
          if (kind !== "replace") throw new Error(`${where} for ${path}: ${readRowIssue(live)}`);
          continue;
        }
        const now = live.value.initial.source_sha256, last = seen.get(path);
        const passedRow = passed.find(item => item?.file_complete && keyOf(item.path) === keyOf(path));
        const read = passedRow?.value.initial.source_sha256 ?? last;
        // An exact literal says by itself what it expects. Line numbers, a removal and a guard do not.
        if (kind !== "replace" && read !== now) {
          const [, , start, end] = row;
          const range = kind !== "update" ? [] : start === "after" ? [end, end] : [start, end];
          refuse(where, path, live, read === undefined ? "the row has no source_sha256 and this session has not read the whole file."
            : "the row has no source_sha256 and the file is no longer as this session last read it.", ...range);
        }
        row[1] = now;
      } else if (row[1].length < 64) {
        const match = rowFor(path, row[1]);
        if (match) row[1] = match.value.initial.source_sha256;
        else if (seen.get(path)?.startsWith(row[1].toLowerCase())) row[1] = seen.get(path);
        else if (live?.file_complete) refuse(where, path, live, `no file revision that starts with ${row[1]} is known.`);
      }
      if (kind !== "replace" || typeof row[2] !== "string" || typeof row[3] !== "string") continue;
      const original = patchHash(row[1]) && rowFor(path, row[1]);
      const count = row[4] ?? 1;
      const converted = original && withFileLineEnds(textOf(original), row[2], row[3], count);
      if (converted) {
        [row[2], row[3]] = converted;
        adjusted.add(path);
      }
    }
    // One original per file, under the spelling that the plan uses for it.
    const rows = new Map();
    for (const {row: [path, hash]} of wanted) {
      const original = patchHash(hash) && rowFor(path, hash);
      if (original && !rows.has(path)) rows.set(path, original.path === path ? original : {...original, path});
    }
    const edited = new Set([...wanted.map(({row}) => row[0]), ...plan.add.map(row => row?.[0])]
      .filter(path => typeof path === "string").map(keyOf));
    const dependencies = new Map();
    for (const [key, list] of known) for (const row of list) {
      const {path, canonical_uri, cwd_relative_path} = row.value.initial;
      // The session's own patches move this fact along, and remove it with the file.
      const source_sha256 = canonical_uri && sessionFact(lastRead(canonical_uri));
      if (source_sha256 && ![key, keyOf(path), cwd_relative_path].some(name => edited.has(name)))
        dependencies.set(canonical_uri, {path, source_sha256});
    }
    // The native owner names a path that could not be read here.
    plan.replace = plan.replace.map(row => Array.isArray(row) && row[1] === undefined
      ? {path: row[0], from: row[2], to: row[3], count: row[4] ?? 1} : row);
    return {plan: Object.fromEntries(kinds.filter(kind => plan[kind].length).map(kind => [kind, plan[kind]])),
      rows: [...rows.values()], adjusted: [...adjusted], dependencies: [...dependencies.values()]};
  };
}