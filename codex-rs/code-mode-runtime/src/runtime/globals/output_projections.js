((savesEvidenceTokens, buildEvidenceLayout, resolveNativeTool, statuses) => {
  "use strict";
  const {ExecutionState, ExecShutdownStatus, RetrievalAvailability} = statuses;
  const {MinValues, MaxValues, MinColumns, MaxColumns, MaxRows} = statuses.EvidenceSequenceLimits;
  const sha256 = s => typeof s === "string" && /^[0-9a-f]{64}$/.test(s);
  const nativeText = r => r?.file_complete === true && r.results?.length === 1 &&
    typeof r.results[0].text === "string" && r.results[0].complete !== false && sha256(r.source_sha256)
    ? r.results[0].text : undefined;
  const output = (compact, full) =>
    JSON.stringify(compact).length < JSON.stringify(full).length ? compact : full;
  const encode = new TextEncoder();

  async function readSymbols(path, names, options = {}) {
    if (!options || typeof options !== "object" || Array.isArray(options) ||
        Reflect.ownKeys(options).some(key => key !== "revision"))
      throw new TypeError("readSymbols takes only an optional revision");
    if (!Array.isArray(names) || names.length === 0 || names.length > 64 ||
        names.some(name => typeof name !== "string" || !name.length)) {
      throw new TypeError("Expected 1 to 64 named source items");
    }
    return resolveNativeTool("read_file")({
      path, revision: options.revision,
      selectors: names.map(name => ({kind: "symbol", name})),
    });
  }

  // Base stays in cell storage; only the observation needs model delivery.
  const hasOwner = source => typeof source?.environment_id === "string" && !!source.environment_id &&
    typeof source.canonical_uri === "string" && !!source.canonical_uri;
  const sameOwner = (a, b) => hasOwner(a) && a.environment_id === b?.environment_id &&
    a.canonical_uri === b.canonical_uri && a.path === b.path;
  async function refreshFile(path, base) {
    if (arguments.length > 2) throw new TypeError("refreshFile takes only a path and optional base");
    if (/^context:/.test(path)) throw new TypeError("Expected a filesystem source path");
    const prior = base?.requestedPath === path && hasOwner(base) &&
      typeof base.text === "string" && sha256(base.sha) ? base : undefined;
    const r = await resolveNativeTool("read_file")({path, if_source_hash: prior?.sha});
    if (r.unchanged === true && sameOwner(prior, r) && r.source_sha256 === prior.sha) {
      return {observation: {kind: "unchanged", sha: prior.sha}, base: prior};
    }
    const text = nativeText(r);
    if (text === undefined || r.source_encoding || /\.html?$/i.test(r.path) ||
        encode.encode(text).length !== r.canonical_bytes) {
      return {observation: {kind: "unprojected", receipt: r}, base: null};
    }
    const next = {requestedPath: path, path: r.path, environment_id: r.environment_id,
      canonical_uri: r.canonical_uri, sha: r.source_sha256, text};
    const full = {kind: "full", sha: next.sha, text};
    if (!sameOwner(prior, next)) return {observation: full, base: next};
    // Use code points so matching prefixes never split surrogate pairs.
    const a = Array.from(prior.text), b = Array.from(text);
    let start = 0, tail = 0;
    const shortest = Math.min(a.length, b.length);
    while (start < shortest && a[start] === b[start]) start++;
    while (tail < shortest - start && a[a.length-1-tail] === b[b.length-1-tail]) tail++;
    const delta = {kind: "delta", base: prior.sha, sha: next.sha,
      start, end: a.length-tail, insert: b.slice(start,b.length-tail).join("")};
    return {observation: output(delta, full), base: next};
  }

  // Both inputs must parse and have no duplicate object keys. Match actual
  // JSON tokens, not parsed value equality (which can normalize distinct bytes).
  function jsonTokenSignature(text) {
    try {
      const root = JSON.parse(text);
      const stack = [root];
      let keys = 0;
      while (stack.length) {
        const value = stack.pop();
        if (value === null || typeof value !== "object") continue;
        if (Array.isArray(value)) {
          for (const member of value) stack.push(member);
        } else {
          for (const key of Object.keys(value)) {
            keys++;
            stack.push(value[key]);
          }
        }
      }
      let tokens = 0;
      const signature = text.replace(/("(?:\\.|[^"\\])*")([ \t\r\n]*:)?|[ \t\r\n]+/gs,
        (_, string, colon) => {
          if (string === undefined) return "";
          if (colon === undefined) return string;
          tokens++;
          return string + ":";
        });
      return tokens === keys ? signature : null;
    } catch {
      return null;
    }
  }
  function isJsonLayoutOnly(before, after) {
    if (before === after || before.length > 65536 || after.length > 65536) return false;
    const prior = jsonTokenSignature(before);
    return prior !== null && prior === jsonTokenSignature(after);
  }

  async function refreshJsonFile(path, previousBase) {
    if (arguments.length > 2) throw new TypeError("refreshJsonFile takes only a path and optional base");
    const result = await refreshFile(path, previousBase);
    const next = result.base;
    if (!/\.json$/i.test(path) || !next || result.observation.kind === "unchanged" ||
        previousBase?.requestedPath !== path || !sameOwner(previousBase, next) || !sha256(previousBase.sha) ||
        typeof previousBase.text !== "string" || previousBase.sha === next.sha ||
        !isJsonLayoutOnly(previousBase.text, next.text)) return result;
    return {base: next, observation: output(
      {kind: "json_layout_only", sha: next.sha, base: previousBase.sha}, result.observation)};
  }

  function groupDiagnostics(r) {
    const original = nativeText(r);
    if (original === undefined || !r.artifact_id || r.retained_artifact_complete !== true)
      return {kind: "unprojected", receipt: r};
    const full = {kind: "full", text: original, artifact_id: r.artifact_id};
    const groups = new Map(), rows = original.split("\n");
    if (rows.at(-1) === "") rows.pop();
    for (const [i,line] of rows.entries()) {
      let row;
      try { row = JSON.parse(line); } catch { return full; }
      // An optional replay wrapper may vary only by attempt. Every other field,
      // including Cargo package/target identity in compiler-message rows, keys the group.
      const replay = row && Object.keys(row).length === 2 &&
        Number.isSafeInteger(row.attempt) && row.diagnostic?.$message_type === "diagnostic";
      if (!replay && row?.$message_type !== "diagnostic" && row?.reason !== "compiler-message")
        return full;
      const diag = replay ? row.diagnostic : row;
      const key = JSON.stringify([replay,diag]);
      if (!groups.has(key)) groups.set(key, {diag, occ: []});
      groups.get(key).occ.push(replay ? [i+1,row.attempt] : [i+1]);
    }
    return output({kind: "grouped", artifact_id: r.artifact_id, groups: [...groups.values()]}, full);
  }
  const workspaceDetailsMissing = "Workspace metadata lacks member or dependency details";
  function cargoEdges(m, packageNameOrId) {
    if (!Array.isArray(m?.packages) || !Array.isArray(m.workspace_members)) {
      throw new TypeError("Expected complete Cargo metadata");
    }
    const ids = new Set(m.workspace_members);
    const members = m.packages.filter(p => ids.has(p.id));
    if (members.length !== ids.size || new Set(members.map(p=>p.id)).size !== ids.size ||
        members.some(p=>typeof p.manifest_path!=="string" || !Array.isArray(p.dependencies))) {
      throw new TypeError(workspaceDetailsMissing);
    }
    const exact = members.find(p=>p.id===packageNameOrId);
    const matches = exact ? [exact] : members.filter(p=>p.name===packageNameOrId);
    if (matches.length !== 1) throw new TypeError(uniquePackageRequired);
    const selected = matches[0], path = p => p?.replaceAll("\\","/").replace(/\/$/,""),
      dir = p => path(p.manifest_path).replace(/\/[^/]+$/,"");
    // Match the path and name, not name alone (a registry crate may share it).
    return members.flatMap(p=>p.dependencies.filter(d=>p.id===selected.id ||
      (d.name===selected.name && typeof d.path==="string" && path(d.path)===dir(selected)))
      .map(d=>({from:p.name, id:p.id, name:d.name, alias:d.rename??null, kind:d.kind??null,
        target:d.target??null, path:d.path??null, source:d.source??null})));
  }
  const uniquePackageRequired = "Expected a unique workspace package; use its Cargo ID";
  // Match the single-package projection's order, including all outgoing edges.
  function cargoEdgesForPackages(m, keys) {
    if (!Array.isArray(keys) || !keys.length || keys.length > 64 ||
        !Array.isArray(m?.packages) || !Array.isArray(m.workspace_members))
      throw new TypeError("Expected complete Cargo metadata and 1–64 package selectors");
    if (keys.length === 1) return [cargoEdges(m, keys[0])];
    const ids = new Set(m.workspace_members);
    const members = m.packages.filter(p => ids.has(p.id));
    if (members.length !== ids.size || new Set(members.map(p=>p.id)).size !== ids.size ||
        members.some(p=>typeof p.manifest_path!=="string" || !Array.isArray(p.dependencies)))
      throw new TypeError(workspaceDetailsMissing);
    const exact = new Map(members.map(p=>[p.id,p]));
    const path = p => p.replaceAll("\\","/").replace(/\/$/,"");
    const selected = keys.map(k => {
      const matches = exact.has(k) ? [exact.get(k)] : members.filter(p=>p.name===k);
      if (matches.length !== 1) throw new TypeError(uniquePackageRequired);
      return matches[0];
    });
    const incoming = new Map(), edges = new Map();
    for (const p of selected) {
      if (edges.has(p.id)) continue;
      edges.set(p.id, []);
      const dir = path(p.manifest_path).replace(/\/[^/]+$/,"");
      if (!incoming.has(p.name)) incoming.set(p.name, new Map());
      const dirs = incoming.get(p.name);
      if (!dirs.has(dir)) dirs.set(dir, []);
      dirs.get(dir).push(p.id);
    }
    for (const p of members) {
      const outward = edges.get(p.id);
      for (const d of p.dependencies) {
        const dirs = incoming.get(d.name);
        const targets = dirs && typeof d.path === "string" ? dirs.get(path(d.path)) : undefined;
        if (!outward && !targets) continue;
        const row = {from:p.name, id:p.id, name:d.name, alias:d.rename??null, kind:d.kind??null,
          target:d.target??null, path:d.path??null, source:d.source??null};
        outward?.push(row);
        for (const target of targets??[]) if (target!==p.id) edges.get(target).push(row);
      }
    }
    return selected.map(p=>edges.get(p.id).map(row=>({...row})));
  }

  // A command wrapper's exit code is not proof of a successful collection.
  // Keep exceptional owner states intact in both command projections.
  function requiresOriginalProcessReceipt(receipt) {
    const pending = receipt.pending_deferred_completions;
    return receipt.success === false || receipt.error != null || receipt.tool_failure != null ||
      receipt.status_only || receipt.completion_recovered === true ||
      receipt.compilation_evidence_reused === true || receipt.subscription_closed === true ||
      receipt.terminal != null || receipt.observations != null ||
      (pending != null && (!Array.isArray(pending) || pending.length > 0)) ||
      receipt.session_capabilities?.shutdown === ExecShutdownStatus.ShutdownConfirmed ||
      receipt.output_truncated || receipt.truncated || receipt.interaction_error;
  }

  function repeatRuns(r) {
    if (r?.exit_code !== 0 || r.session_id != null || requiresOriginalProcessReceipt(r) ||
        (r.execution_state != null && r.execution_state !== ExecutionState.Exited) ||
        (r.process_exited != null && r.process_exited !== true) ||
        r.output_drained === false ||
        r.streams_complete !== true || r.retained_artifact_complete !== true ||
        !r.raw_output_artifact_id || typeof r.stdout !== "string" || r.stderr !== "") {
      return {kind: "unprojected", receipt: r};
    }
    const full = {kind:"full", text:r.stdout, artifact_id:r.raw_output_artifact_id};
    const runs = [];
    for (const line of r.stdout.match(/[^\n]*\n|[^\n]+$/g) ?? []) {
      if (runs.at(-1)?.[1] === line) runs.at(-1)[0]++;
      else runs.push([1,line]);
    }
    return output({kind:"runs", artifact_id:r.raw_output_artifact_id, runs},full);
  }

  function factorContracts(names) {
    if (!Array.isArray(names) || !names.length || names.length > 64 ||
        names.some(n=>typeof n!=="string" || !n.length)) throw new TypeError("Expected 1 to 64 exact tool names");
    const descriptions = names.map(n=>resolve_tool(n).description);
    const entries = descriptions.map(s=>s.split("\n")), counts = new Map();
    for (const row of entries) for (const line of row) counts.set(line,(counts.get(line)??0)+1);
    const table = [...counts].filter(([s,n])=>n>1 && s.length>=24).map(([s])=>s);
    const indices = new Map(table.map((s,i)=>[s,i]));
    return output({kind:"factored", names, table, rows:entries.map(row=>row.map(s=>indices.get(s)??s))},
      {kind:"full", names, descriptions});
  }

  function processDelta(receipt) {
    // No caching, polling, or launching; preserve the owner's identity and recovery.
    const {session_id, session_capabilities, continuation, output, stdout, stderr, streams_complete,
      stream_chunks_complete, raw_output_artifact_id, retained_artifact_complete,
      exit_code, execution_state, process_exited, output_reference, recovery, chunk_id,
      stream_ranges, current_chunk_display_complete, output_reduced, success, output_drained,
      pending_deferred_completions} = receipt;
    if (requiresOriginalProcessReceipt(receipt) || (exit_code != null && exit_code !== 0) ||
        !("exit_code" in receipt || "execution_state" in receipt || "process_exited" in receipt)) {
      return {kind:"unprojected", receipt};
    }
    return {kind:"delta", session_id, session_capabilities, continuation, output, stdout, stderr,
      streams_complete, stream_chunks_complete, raw_output_artifact_id, retained_artifact_complete,
      exit_code, execution_state, process_exited, output_reference, recovery, chunk_id, stream_ranges,
      current_chunk_display_complete, output_reduced, success, output_drained,
      pending_deferred_completions};
  }

  // Native page and rows displays use the read projector automatically. These
  // helpers also expose reversible packets to scripts with their own fields.
  // The caller keeps the owning selection and continuation, not just the packet.
  // Native structured JSON keeps wide integers as BigInt. Count their exact
  // JSON decimal bytes without altering the packet or rounding through Number.
  const structuredPacketBytes = packet => encode.encode(JSON.stringify(packet, (_key, value) =>
    typeof value === "bigint" ? JSON.rawJSON(value.toString()) : value)).length;

  function packStructuredRows(page, fields) {
    if (!Array.isArray(fields) || fields.length < 1 || fields.length > 64 ||
        new Set(fields).size !== fields.length ||
        fields.some(f => typeof f !== "string" || (f !== "" && !f.startsWith("/")) || /~(?:[^01]|$)/.test(f)))
      throw new TypeError("Expected 1 to 64 unique RFC 6901 field pointers");
    const plain = {page};
    if (page?.coverage_complete !== true || page.malformed_rows !== 0 ||
        !Array.isArray(page.rows) || page.rows.length === 0 || page.rows.length > 1000 ||
        page.rows.some(r => !Number.isSafeInteger(r?.row) || !r.value ||
          typeof r.value !== "object" || Array.isArray(r.value))) return plain;

    const columns = new Map();
    for (const field of fields) {
      const values = new Map();
      let strings = 0, usable = true;
      for (const {value} of page.rows) {
        if (!Object.hasOwn(value, field) || value[field] === null) continue;
        const v = value[field];
        if (typeof v !== "string") { usable = false; break; }
        strings++;
        if (!values.has(v)) values.set(v, values.size);
      }
      if (usable && values.size < strings) columns.set(field, values);
    }
    if (!columns.size) return plain;
    const dictionaries = Object.fromEntries([...columns].map(([f, v]) => [f, [...v.keys()]]));
    const rows = page.rows.map(r => ({...r, value:Object.fromEntries(Object.entries(r.value)
      .map(([f, v]) => [f, typeof v === "string" && columns.has(f) ? columns.get(f).get(v) : v]))}));
    const packed = {page:{...page, rows}, dictionaries};
    return structuredPacketBytes(packed) < structuredPacketBytes(plain) ? packed : plain;
  }

  // Key positions follow the caller's field list; a missing key has
  // no pair, while a present null has a pair. Reuse any value dictionaries.
  function packSparseStructuredRows(page, fields) {
    const baseline = packStructuredRows(page, fields);
    if (page?.coverage_complete !== true || page.malformed_rows !== 0 ||
        !Array.isArray(page.rows) || !page.rows.length || page.rows.length > 1000) return baseline;
    const positions = new Map(fields.map((key, i) => [key, i]));
    const rows = [];
    for (const r of baseline.page.rows) {
      if (!Number.isSafeInteger(r?.row) || !r.value ||
          typeof r.value !== "object" || Array.isArray(r.value)) return baseline;
      const value = [];
      for (const [key, v] of Object.entries(r.value)) {
        if (!positions.has(key)) return baseline;
        value.push(positions.get(key), v);
      }
      rows.push({...r, value});
    }
    const packed = {...baseline, page:{...baseline.page, rows}, fields};
    return structuredPacketBytes(packed) < structuredPacketBytes(baseline) ? packed : baseline;
  }
  function decodeSparseRows(page, fields) {
    if (fields === undefined) return page;
    if (!Array.isArray(fields) || fields.length < 1 || fields.length > 64 ||
        new Set(fields).size !== fields.length ||
        fields.some(f => typeof f !== "string" || (f !== "" && !f.startsWith("/")) || /~(?:[^01]|$)/.test(f)) ||
        !Array.isArray(page?.rows) || page.rows.length > 1000)
      throw new TypeError("Invalid sparse structured rows");
    const rows = page.rows.map(r => {
      if (!Number.isSafeInteger(r?.row) || !Array.isArray(r.value) || r.value.length % 2 ||
          r.value.length > fields.length * 2) throw new TypeError("Invalid sparse row");
      const pairs = [], seen = new Set();
      for (let i = 0; i < r.value.length; i += 2) {
        const index = r.value[i];
        if (!Number.isSafeInteger(index) || !Object.hasOwn(fields, index) || seen.has(index))
          throw new TypeError("Invalid sparse field index");
        seen.add(index);
        pairs.push([fields[index], r.value[i+1]]);
      }
      return {...r, value:Object.fromEntries(pairs)};
    });
    return {...page, rows};
  }

  function unpackStructuredRows({page, fields, dictionaries}) {
    page = decodeSparseRows(page, fields);
    if (dictionaries === undefined) return page;
    if (!dictionaries || typeof dictionaries !== "object" || Array.isArray(dictionaries) ||
        !Array.isArray(page?.rows) || page.rows.length > 1000 || Object.keys(dictionaries).length > 64 ||
        Object.values(dictionaries).some(values => !Array.isArray(values) ||
          values.length > 1000 || values.some(v => typeof v !== "string")))
      throw new TypeError("Invalid structured row dictionaries");
    const rows = page.rows.map(r => ({...r, value:Object.fromEntries(Object.entries(r.value)
      .map(([f, v]) => {
        if (!Object.hasOwn(dictionaries, f) || v === null) return [f, v];
        if (!Number.isSafeInteger(v) || v < 0 || !Object.hasOwn(dictionaries[f], v))
          throw new TypeError("Invalid structured row dictionary index");
        return [f, dictionaries[f][v]];
      }))}));
    return {...page, rows};
  }

  // Opt-in for application JSON, never an automatic rewrite of native receipts.
  // Preflight bounds the traversal and avoids serializing getters, sparse arrays,
  // cycles, or values without faithful ordinary JSON display semantics.
  function evidenceJson(value) {
    let budget = 32768;
    function admissible(item, depth) {
      if (--budget < 0 || depth > 16) return false;
      if (typeof item === "string") return (budget -= item.length) >= 0;
      if (typeof item === "number") return Number.isFinite(item) && !Object.is(item, -0);
      if (typeof item === "bigint")
        return item >= -9223372036854775808n && item <= 18446744073709551615n;
      if (item === null || typeof item === "boolean") return true;
      if (typeof item !== "object") return false;
      const array = Array.isArray(item), proto = Object.getPrototypeOf(item);
      if (array ? proto !== Array.prototype || item.length > 8192 :
          proto !== Object.prototype && proto !== null) return false;
      if ("toJSON" in item || JSON.isRawJSON(item)) return false;
      const keys = Object.keys(item);
      if (array && keys.length !== item.length) return false;
      return keys.every((key, i) => {
        const field = Object.getOwnPropertyDescriptor(item, key);
        return (!array || key === String(i)) && "value" in field &&
          (budget -= key.length) >= 0 && admissible(field.value, depth + 1);
      });
    }
    if (!admissible(value, 0)) return null;
    // Match Code Mode text() display, including the exact wide-integer marker.
    return JSON.stringify(value, (_key, item) =>
      typeof item === "bigint" ? {$bigint: item.toString()} : item);
  }

  const isEvidenceId = value => Number.isSafeInteger(value) && value >= 0 && !Object.is(value, -0);
  function packEvidenceSequence(values) {
    if (!Array.isArray(values) || values.length < MinValues || values.length > MaxValues) return values;
    const plain = evidenceJson(values);
    if (plain === null) return values;
    const layout = buildEvidenceLayout(plain);
    if (typeof layout !== "string") return values;
    const {ranges, columns} = JSON.parse(layout);
    const packet = ranges ? {ranges} : pack_context_rows(values, columns);
    if (packet === values) return values;

    const compact = evidenceJson(packet);
    return compact !== null && savesEvidenceTokens(plain, compact) ? packet : values;
  }
  const invalidEvidenceSequence = "Invalid packed evidence sequence";
  function unpackEvidenceSequence(packet) {
    if (Array.isArray(packet)) return packet;
    if (packet === null || typeof packet !== "object")
      throw new TypeError(invalidEvidenceSequence);
    if (Object.keys(packet).length === 1 && Array.isArray(packet.ranges) &&
        packet.ranges.length > 0 && packet.ranges.length <= MaxValues) {
      const values = [];
      for (const pair of packet.ranges) {
        if (!Array.isArray(pair) || pair.length !== 2 ||
            !isEvidenceId(pair[0]) || !isEvidenceId(pair[1]) ||
            pair[0] > pair[1] || (values.length && pair[0] <= values.at(-1)) ||
            pair[1] - pair[0] >= MaxValues - values.length)
          throw new TypeError("Invalid packed evidence range");
        for (let offset = 0; offset <= pair[1] - pair[0]; offset++) values.push(pair[0] + offset);
      }
      return values;
    }
    const {columns, rows} = packet;
    if (Object.keys(packet).length === 2 && Array.isArray(columns) && Array.isArray(rows) &&
        columns.length >= MinColumns && columns.length <= MaxColumns && new Set(columns).size === columns.length &&
        [...columns].every(key => typeof key === "string") && rows.length <= MaxRows &&
        [...rows].every(row => Array.isArray(row) && row.length === columns.length &&
          Object.keys(row).length === row.length && [...row].every(cell => cell !== undefined))) {
      return rows.map(row => Object.fromEntries(columns.map((key, i) => [key, row[i]])));
    }
    throw new TypeError(invalidEvidenceSequence);
  }

  // Narrow policy for workflows that define all stderr or a nonzero exit as
  // unexpected. Never infer success from the quiet display string.
  function expectedCommand(receipt) {
    const ref = receipt?.output_reference;
    if (receipt?.quiet_success !== true || receipt.success !== true || receipt.exit_code !== 0 ||
        receipt.process_exited !== true || receipt.output_drained !== true || receipt.streams_complete !== true ||
        typeof receipt.stdout !== "string" || receipt.stderr !== "" || receipt.session_id != null ||
        receipt.error != null || receipt.tool_failure || receipt.raw_output_artifact_retention_limit_hit ||
        !ref?.capture_complete || ref.retrieval_availability !== RetrievalAvailability.Available || ref.missing_bytes !== 0 ||
        typeof ref.artifact_id !== "string" || !ref.artifact_id ||
        !Number.isSafeInteger(ref.retained_bytes) || ref.retained_bytes < 1) return null;
    return {exit_code:0, artifact_id:ref.artifact_id, bytes:ref.retained_bytes};
  }

  return Object.freeze({readSymbols, refreshFile, refreshJsonFile, groupDiagnostics, cargoEdges, cargoEdgesForPackages, repeatRuns,
    factorContracts, processDelta, packStructuredRows, packSparseStructuredRows, unpackStructuredRows,
    packEvidenceSequence, unpackEvidenceSequence, expectedCommand});
})
