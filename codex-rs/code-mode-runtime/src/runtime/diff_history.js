function installDiffHistory({patchPath}, {reviewBudget, hunkHeader, sectionList}) {
  // KDA CurrentHunk, paired for both sides of KD4's tracked, LF-framed diff.
  // Consume records by header counts: "+++ " inside a hunk is still an addition.
  const changedSections = diff => {
    const result = sectionList(reviewBudget());
    const incomplete = () => ({complete:false, reason:"invalid or incomplete tracked diff", sections:[]});
    if (!diff.endsWith("\n")) return incomplete();
    let left, right, last;
    const flush = () => {
      if (left.count || right.count) result.append(left, right);
      left = {start:left.start + left.count, count:0, text:"", remaining:left.remaining};
      right = {start:right.start + right.count, count:0, text:"", remaining:right.remaining};
      last = undefined;
    };
    const side = (start, count = "1") => ({
      start:Number(start) + (count === "0" ? 1 : 0), remaining:Number(count), count:0, text:"",
    });
    for (const [line] of diff.matchAll(/[^\n]*\n/g)) {
      if (line === "\\ No newline at end of file\n") {
        if (!last) return incomplete();
        if (last !== "context") last.text = last.text.slice(0,-1);
        last = undefined;
        continue;
      }
      if (left && (left.remaining || right.remaining)) {
        if (line[0] === " ") {
          if (!left.remaining || !right.remaining) return incomplete();
          flush();
          left.remaining--; right.remaining--;
          left.start++; right.start++;
          last = "context";
        } else {
          if (line[0] !== "-" && line[0] !== "+") return incomplete();
          if (line[0] === "-" && right.count) flush();
          last = line[0] === "-" ? left : right;
          if (!last.remaining) return incomplete();
          last.remaining--;
          last.count++;
          last.text += line.slice(1);
        }
        continue;
      }
      if (line.startsWith("@@ ")) {
        const match = hunkHeader.exec(line.slice(0,-1));
        if (!match) return incomplete();
        if (left) flush();
        left = side(match[1], match[2]);
        right = side(match[3], match[4]);
        if (!left.start || !right.start || !left.remaining && !right.remaining ||
            !Number.isSafeInteger(left.start + left.remaining) ||
            !Number.isSafeInteger(right.start + right.remaining)) return incomplete();
      } else if (left || line.startsWith("@@")) return incomplete();
    }
    if (left) {
      if (left.remaining || right.remaining) return incomplete();
      flush();
    }
    // A rename without content changes or an empty file can have no hunks.
    if (!left && !diff.includes("\nsimilarity index 100%\n") &&
        !/\n(?:new|deleted) file mode /.test(diff)) return incomplete();
    return result.finish();
  };

  // Restore only derived history views. No snapshot row, native receipt,
  // freshness or proof survives through this optional presentation recipe.
  const rememberHistory = registerCommandEvidence.installHistory((result, hidden) => {
    const all = [];
    let index = 0;
    const attach = file => {
      const diff = file.diff;
      Object.defineProperty(file, "changed", {get: () => changedSections(diff)});
      all.push(file);
    };
    for (const file of result.files) {
      if (!file.diff_omitted) attach(file);
      else {
        const diff = hidden[index++];
        const full = {path:file.path, before:file.before, after:file.after, diff};
        attach(full);
        Object.defineProperties(file, {diff:{value:diff}, changed:{get: () => full.changed}});
      }
    }
    for (; index < hidden.length; index++) {
      const [before, after, diff] = hidden[index];
      attach({path:after, before, after, diff});
    }
    Object.defineProperty(result, "all_files", {value:all});
    rememberHistory(result, hidden);
  });
  Object.defineProperty(globalThis, "diff_turn_changes", {
    value: async function diff_turn_changes(paths) {
      if (paths !== undefined && (!Array.isArray(paths) || !paths.length || !paths.every(patchPath)))
        throw new TypeError("expected nonempty workspace-relative paths or omit paths");
      const requested = paths && new Set(paths.map(path => path.replaceAll("\\", "/").replace(/^\.\//, "")));
      const [row] = await read_files(["context:turn-diff"], {full:true});
      const snapshot = JSON.parse(full_read_text(row));
      if (snapshot.scope !== "tracked_patch_history" || snapshot.current_source_verified !== false ||
          row.value.initial.environment_id !== "host-context" || !Array.isArray(snapshot.files))
        throw Object.assign(new Error("tracked patch history unavailable"), {evidence:row});
      // Match review_patch's text budget; the complete historical row
      // remains available for omitted diffs without another acquisition.
      let remaining = 32768;
      const missing = new Set(requested);
      const files = [], all_files = [];
      let omitted = 0, omitted_bodies = 0;
      for (const {before, after, diff} of snapshot.files) {
        if (typeof before !== "string" || typeof after !== "string" || typeof diff !== "string")
          throw Object.assign(new Error("invalid tracked patch entry"), {evidence:row});
        if (requested && !requested.has(before) && !requested.has(after)) continue;
        missing.delete(before);
        missing.delete(after);
        const file = {path:after, before, after, diff};
        Object.defineProperty(file, "changed", {get: () => changedSections(diff)});
        all_files.push(file);
        if (files.length >= 128) { omitted++; continue; }
        if (diff.length <= remaining) {
          remaining -= diff.length;
          files.push(file);
        } else {
          // Bound serialization, not access. Keep even a single oversized hunk
          // available in this cell without another read at a different revision.
          omitted_bodies++;
          files.push(Object.defineProperties({path:after, before, after, diff_omitted:true}, {
            diff:{value:diff}, changed:{get: () => file.changed},
          }));
        }
      }
      const complete = !missing.size && !omitted && !omitted_bodies;
      const result = {...snapshot, files, complete, omitted, omitted_bodies, unmatched:[...missing]};
      if (omitted || omitted_bodies)
        result.recovery = "Use result.all_files for all matched bodies; history only. Check availability after load.";
      Object.defineProperties(result, {snapshot:{value:row}, all_files:{value:all_files}});
      const hidden = [];
      for (let i = 0; i < all_files.length; i++) {
        const {before, after, diff} = all_files[i];
        if (i >= files.length) hidden.push([before, after, diff]);
        else if (files[i].diff_omitted) hidden.push(diff);
      }
      rememberHistory(result, hidden);
      return result;
    },
  });
}
