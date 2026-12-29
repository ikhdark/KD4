// Reversible packing of structured rows, for scripts that print their own fields.
(() => {
  "use strict";
  const encode = new TextEncoder();

  // Native page and rows displays use the read projector automatically.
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
  return Object.freeze({packSparseStructuredRows});
})
