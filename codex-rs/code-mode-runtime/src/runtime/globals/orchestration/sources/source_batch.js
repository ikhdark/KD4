function installSourceBatch({fail, integer, bytes, isLineWindow}, exactLineSpan) {
  // An index over existing receipts, never a replacement for their authority.
  // No cell-global cache: a new batch cannot inherit another read's coverage.
  Object.defineProperty(globalThis, "source_batch", {
    value: function source_batch(rows) {
      const check = (ok, message, evidence = rows) => {
        if (!ok) fail("source_batch: " + message, evidence);
      };
      check(Array.isArray(rows) && rows.length <= 32, "expected up to 32 read_files rows");
      const entries = new Map();
      const relative = new Map();
      for (const row of rows) {
        const path = row?.path;
        check(typeof path === "string" && path.trim() && !entries.has(path) &&
          (row.status === "fulfilled" || row.status === "rejected"), "expected distinct read_files paths");
        const value = row.value;
        const initial = value?.initial;
        if (row.status === "rejected") {
          entries.set(path, { row, info: { path, state: "rejected",
            reason: String(row.reason?.message ?? row.reason) } });
          continue;
        }
        const { environment_id, path: resolved, source_sha256, git_source } = initial ?? {};
        check(typeof environment_id === "string" && environment_id && typeof resolved === "string" && resolved && typeof source_sha256 === "string" &&
          /^[a-f0-9]{64}$/.test(source_sha256), "missing source identity: " + path);
        const state = value.unchanged === true ? "unchanged" :
          value.selection_complete === false ? "clipped" :
          row.file_complete && value.file_complete ? "full" : "partial";
        const info = { path, state, environment_id, resolved, source_sha256,
          ...(initial.module_resolution && { requested_path: initial.requested_path,
            resolved_path: resolved, module_resolution: initial.module_resolution }),
          ...(git_source && { commit: git_source.commit_oid }) };
        entries.set(path, { row, info });
        const alias = initial.cwd_relative_path;
        if (state === "full" && path === resolved && !git_source && !initial.module_resolution &&
            initial.snapshot_original_utf8 === true && typeof alias === "string" && alias &&
            !alias.includes(":") && alias.split("/").every(part => part && part !== "." && part !== "..")) {
          relative.set(alias, relative.has(alias) ? null : path);
        }
      }
      const manifest = () => Array.from(entries.values(), ({ info }) => ({ ...info }));
      const delta = prior => {
        check(Array.isArray(prior) && prior.length <= 32, "expected a prior manifest");
        const before = new Map(prior.map(info => [info.path, info]));
        check(before.size === prior.length, "duplicate prior paths");
        const changes = [];
        for (const [path, { info }] of entries) {
          const old = before.get(path);
          before.delete(path);
          const status = info.state === "rejected" ? "unavailable" : !old ? "new_scope" :
            old.state === "rejected" || !/^[a-f0-9]{64}$/.test(old.source_sha256) ? "unknown" :
            old.environment_id !== info.environment_id || old.resolved !== info.resolved ||
            old.commit !== info.commit ? "different_source" :
            old.source_sha256 === info.source_sha256 ? "same_hash" : "changed";
          changes.push({ path, status });
        }
        for (const path of before.keys()) changes.push({ path, status: "outside_scope" });
        return changes;
      };
      const file = path => {
        const entry = entries.get(path);
        check(entry && entry.info.state !== "rejected", "unavailable path: " + path);
        const { row, info } = entry;
        const initial = row.value.initial;
        check(initial.source_sha256 === info.source_sha256 && initial.path === info.resolved &&
          initial.environment_id === info.environment_id && row.path === path, "receipt changed: " + path);
        if (entry.text === undefined) entry.text = full_read_text(row);
        return entry;
      };
      const lines = path => {
        const entry = file(path);
        if (!entry.offsets) {
          const { text } = entry;
          const end = entry.row.value.initial.total_lines;
          check(end <= 250000, "narrow the selection for a large line index: " + path);
          const span = exactLineSpan({ text, selector: { kind: "lines", start: 1, end } });
          check(span || (end === 0 && text === ""), "inconsistent line count: " + path);
          entry.offsets = span?.offsets ?? [0];
        }
        return entry;
      };
      const group = (requests, width, project) => {
        check(Array.isArray(requests) && requests.length > 0 && requests.length <= 64,
          "expected 1–64 requests");
        return Array.from(requests, tuple => {
          check(Array.isArray(tuple) && tuple.length === width, "invalid request tuple");
          return project(...tuple);
        });
      };
      // Resolve only display queries. Keep the published path on every
      // result, and never retarget drafts or refreshes through an alias.
      const displayGroup = (requests, width, project) => group(requests, width, (path, ...args) => {
        if (typeof path === "string" && !entries.has(path)) {
          const key = relative.get(path.replaceAll("\\", "/"));
          check(key !== null, "ambiguous cwd-relative path: " + path);
          if (key !== undefined) path = key;
        }
        return project(path, ...args);
      });
      const window = (path, start, end) => {
        const { text, offsets, info } = lines(path);
        check(isLineWindow("lines", start, end) && end < offsets.length, "range outside source: " + path);
        return { path, source_sha256: info.source_sha256, start, end,
          text: text.slice(offsets[start - 1], offsets[end]) };
      };
      const unique = (path, needle) => {
        const { text } = file(path);
        check(typeof needle === "string" && needle.length, "expected a nonempty literal");
        const at = text.indexOf(needle);
        check(at >= 0 && text.indexOf(needle, at + 1) < 0, "missing or ambiguous literal: " + path);
        return at;
      };
      const draft = (requests, width, build) => {
        return group(requests, width, (path, ...args) => {
          const entry = file(path);
          const { info, row } = entry;
          const initial = row.value.initial;
          check(!initial.module_resolution && !initial.git_source && !info.commit &&
            (initial.readback_sha256 === info.source_sha256 || (initial.snapshot_original_utf8 === true &&
              (initial.canonical_sha256 ?? info.source_sha256) === info.source_sha256)),
            "draft needs one live original UTF-8 snapshot per path: " + path);
          // A retained row can keep its length and receipt fields after an
          // in-memory edit. Bind the actual immutable text used for anchors
          // and edge trimming to the publication guard, once per snapshot.
          entry.draftDigest ??= snapshotBytes(entry.text);
          check(entry.text.isWellFormed() && entry.draftDigest === info.source_sha256,
            "draft source bytes differ from the guarded snapshot: " + path);
          return [path, info.source_sha256, ...build(path, ...args)];
        });
      };

      const batch = {
        rows, manifest, delta,
        async refresh() {
          const hashes = [];
          for (const [path, { info }] of entries) {
            check(info.state === "full" && !info.commit, "refresh requires full live sources: " + path);
            file(path);
            hashes.push([path, info.source_sha256]);
          }
          const fresh = await read_files([...entries.keys()], {
            full: true, refresh_hashes: Object.fromEntries(hashes),
          });
          return { rows: fresh, delta: source_batch(fresh).delta(manifest()) };
        },
        windows(requests) {
          let remaining = 8 * 1024 * 1024;
          const windows = displayGroup(requests, 3, (path, start, end) => {
            // Display windows may clip like read_files. Drafts use strict window().
            check(isLineWindow("lines", start, end), "invalid line window: " + path);
            const result = window(path, start, Math.min(end, lines(path).offsets.length - 1));
            if (result.end !== end) {
              result.requested_end = end;
              result.clamped = true;
              result.selection_complete = false;
            }
            remaining -= bytes(result.text);
            check(remaining >= 0, "requested windows exceed 8 MiB");
            return result;
          });
          registerSourceWindows(windows, remaining, window);
          return windows;
        },
        numbered(requests) {
          let remaining = 50000;
          // Full snapshots use the same ordered windows and clipping evidence
          // as windows(); no request means the original line_ranges selection.
          const selected = new Map();
          if (requests === undefined) {
            for (const [path, { row }] of entries) {
              check(Array.isArray(row.value?.line_windows), "expected line_ranges results: " + path);
              selected.set(path, row.value.line_windows);
            }
          } else {
            for (const { path, source_sha256, ...range } of batch.windows(requests)) {
              if (!selected.has(path)) selected.set(path, []);
              selected.get(path).push(range);
            }
          }
          return Array.from(selected, ([path, windows]) => {
            return { ...entries.get(path).info, windows: windows.map(({ text, ...range }) => {
              remaining -= range.end - range.start + 1;
              check(remaining >= 0, "numbered output exceeds 50000 lines");
              const span = exactLineSpan({ text, selector: { kind: "lines", ...range } });
              check(span, "inconsistent window: " + path);
              const numbered = [];
              for (let i = 0; i < span.offsets.length - 1; ++i)
                numbered.push([range.start + i, text.slice(span.offsets[i], span.offsets[i + 1])]);
              return { ...range, lines: numbered };
            }) };
          });
        },
        find(literal, context = 0) {
          const needles = Array.isArray(literal) ? [...new Set(literal)] : [literal];
          check(needles.length > 0 && needles.length <= 32 &&
            needles.every(s => typeof s === "string" && s && !/[\r\n]/.test(s)) &&
            Number.isInteger(context) && context >= 0 && context <= 20,
            "expected 1–32 line literals and 0–20 context lines");
          let remaining = 50000;
          return Array.from(entries.keys(), path => {
            const { text, offsets, info } = lines(path);
            const ranges = [];
            for (let n = 1; n < offsets.length; ++n) {
              const line = text.slice(offsets[n - 1], offsets[n]);
              if (needles.length === 1 ? !line.includes(needles[0]) : !needles.some(s => line.includes(s))) continue;
              check(--remaining >= 0, "more than 50000 matching lines; narrow the query");
              const start = Math.max(1, n - context);
              const end = Math.min(offsets.length - 1, n + context);
              const last = ranges.at(-1);
              if (last && start <= last.end + 1) {
                last.end = end;
                last.hits.push(n);
              } else ranges.push({ start, end, hits: [n] });
            }
            return { ...info, matches: ranges.map(range => ({ ...range,
              text: text.slice(offsets[range.start - 1], offsets[range.end]) })) };
          });
        },
        focus(requests, context = 0) {
          return focusSource({integer, group:displayGroup, lines, check, isLineWindow, window, bytes}, requests, context);
        },
        locate(requests) {
          return displayGroup(requests, 2, (path, offset) => {
            const { text, offsets, info } = lines(path);
            check(Number.isSafeInteger(offset) && offset >= 0 && offset < text.length,
              "expected an in-source UTF-16 offset: " + path);
            let lo = 0, hi = offsets.length - 1;
            while (hi - lo > 1) {
              const mid = Math.floor((hi + lo) / 2);
              if (offsets[mid] <= offset) lo = mid;
              else hi = mid;
            }
            return { path, source_sha256: info.source_sha256, offset, line: lo + 1, column: offset - offsets[lo] + 1 };
          });
        },
        between(requests) {
          let remaining = 8 * 1024 * 1024;
          return displayGroup(requests, 3, (path, left, right) => {
            const { info, text } = file(path);
            const start = unique(path, left) + left.length, end = unique(path, right);
            check(start <= end, "overlapping or reversed anchors: " + path);
            const body = text.slice(start, end);
            remaining -= bytes(body);
            check(remaining >= 0, "requested spans exceed 8 MiB");
            return { path, source_sha256: info.source_sha256, start, end, text: body };
          });
        },
        replace(requests) {
          const seen = new Set();
          return { replace: draft(requests, 3, (path, from, to) => {
            check(!seen.has(path), "one literal per file in b.replace; use apply_patch_plan with original ranges or counted literals: " + path);
            seen.add(path);
            unique(path, from);
            check(typeof to === "string" && from !== to, "expected a changed literal");
            return [from, to, 1];
          }) };
        },
        pinRanges(key, requests) {
          return pinSourceRanges({check, draft, lines, batch}, key, requests);
        },
        ranges(requests) {
          // KDA prepare_edits: validate the original ranges before trimming.
          // Shared context must not conceal a conflict between two requests.
          const before = [], last = new Map();
          const update = draft(requests, 4, (path, start, end, replacement) => {
            const { info } = entries.get(path);
            const key = info.resolved;
            // Like KDA workspace_edits, a gap consumes no original lines.
            // Retain each insertion in request order, including equal positions.
            if (start === "after") {
              check(Number.isSafeInteger(end) && end >= 0 && end < lines(path).offsets.length,
                "insertion outside source: " + path);
              before.push({ path, source_sha256: info.source_sha256, after: end, text: "" });
            } else {
              before.push(window(path, start, end));
            }
            check((start === "after" ? end : start - 1) >= (last.get(key) ?? 0),
              "overlapping or unordered ranges: " + path);
            last.set(key, end);
            check(Array.isArray(replacement) && (replacement.length || start !== "after"),
              "expected a line array; [] deletes an inclusive range only");
            return [start, end, Array.from(replacement, line => {
              check(typeof line === "string" && !/[\r\n\0]/.test(line), "invalid replacement line");
              return line;
            })];
          });
          // Keep at least one line on each side of an ordinary replacement.
          // Explicit gap insertions already have no preimage to trim.
          for (const edit of update) {
            const [path, , start, end, replacement] = edit;
            if (start === "after") continue;
            const entry = lines(path);
            const { text, offsets } = entry;
            const length = end - start + 1;
            if (length === 1 || replacement.length <= 1) continue;
            // A BOM can change the native hunk's interpretation of line one.
            if (text.startsWith("\uFEFF") && replacement.some(line => line.startsWith("\uFEFF"))) continue;
            const line = n => text.slice(offsets[n-1], offsets[n]).replace(/\r?\n$/, "");
            const limit = Math.min(length, replacement.length) - 1;
            let left = 0, right = 0;
            while (left < limit && line(start + left) === replacement[left]) left++;
            // When lines shift, mixed endings depend on the original donor
            // positions. Don't move the suffix across different donors.
            if (length !== replacement.length)
              entry.mixedEndings ??= text.includes("\r\n") && /(?:^|[^\r])\n/.test(text);
            if (length === replacement.length || !entry.mixedEndings) {
              while (left + right < limit && line(end - right) === replacement.at(-1 - right)) right++;
            }
            if (left || right) {
              edit[2] += left;
              edit[3] -= right;
              edit[4] = replacement.slice(left, replacement.length - right);
            }
          }
          return { before, plan: { update } };
        },
        // Match materialize_line_edits: kept lines own their endings, but a generated
        // separator at an unterminated EOF is only needed if another line follows.
        previewRanges(requests) {
          const result = batch.ranges(requests);
          const files = new Map();
          let remaining = 8 * 1024 * 1024;
          const append = (file, part, pending) => {
            if (file.pending) {
              file.parts.push(file.newline);
              remaining -= file.newline.length;
            }
            remaining -= part.length;
            check(remaining >= 0, "preview exceeds 8 Mi UTF-16 units");
            file.parts.push(part);
            file.pending = pending;
          };
          const keep = (file, end) => {
            if (end <= file.cursor) return;
            const {original, offsets, cursor, bom} = file;
            const kept = original.slice(cursor ? offsets[cursor] : bom.length, offsets[end]);
            append(file, kept, !kept.endsWith("\n"));
          };
          for (const [path, hash, start, end, replacement] of result.plan.update) {
            const {text, offsets} = lines(path);
            let file = files.get(path);
            if (!file) {
              const newline = text.includes("\r\n") ? "\r\n" : "\n";
              check(!/\r(?!\n)/.test(text) && (newline === "\n" || !/(?:^|[^\r])\n/.test(text)),
                "preview needs uniform LF or CRLF line endings: " + path);
              const bom = text.startsWith("\uFEFF") ? "\uFEFF" : "";
              file = {path, hash, newline, original:text, offsets, bom, parts:[bom], cursor:0, pending:false};
              files.set(path, file);
              remaining -= bom.length;
            }
            keep(file, start === "after" ? end : start - 1);
            for (const line of replacement) {
              check(!line.startsWith("\uFEFF") && line.isWellFormed(), "ambiguous signature or malformed line: " + path);
              append(file, line, true);
            }
            file.cursor = end;
          }
          const expected = Array.from(files.values(), file => {
            const {path, hash, original, offsets, parts} = file;
            keep(file, offsets.length - 1);
            if (file.pending && (!original || original.endsWith("\n"))) append(file, "", false);
            const text = parts.join("");
            check(text !== original, "unchanged postimage: " + path);
            return {path, source_sha256:hash, text};
          });
          return {...result, expected};
        },
        compose(path, start, end, parts) {
          return composeSource({check, window, lines, batch}, path, start, end, parts);
        },
        move(path, start, end, after) {
          const block = window(path, start, end);
          check(Number.isSafeInteger(after) && (after < start - 1 || after > end),
            "move destination must be outside the block and change its position: " + path);
          const body = start === 1 ? block.text.replace(/^\uFEFF/, "") : block.text;
          const insert = [path, "after", after, body.replace(/\r?\n$/, "").split(/\r?\n/)];
          const remove = [path, start, end, []];
          return batch.previewRanges(after < start ? [insert, remove] : [remove, insert]);
        },
      };
      return batch;
    },
  });
  Object.defineProperty(globalThis, "read_sources", {
    value: async function read_sources(paths, options) {
      return source_batch(await read_files(paths, options));
    },
  });
}
