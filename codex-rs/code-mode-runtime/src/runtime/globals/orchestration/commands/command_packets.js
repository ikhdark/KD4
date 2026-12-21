function createCommandPackets({ownDescriptor, nativeIsArray, defineProperty, nativeJSON, nativeStringify}) {
  // Snapshot caller-owned receipts and give observers separate progress
  // views. Account for immutable, privately owned packets only once.
  const nativeIsProxy = globalThis.__codex_is_proxy;
  const ownNames = Object.getOwnPropertyNames;
  const getPrototype = Object.getPrototypeOf;
  const nativeString = String;
  const createObject = Object.create;
  const NativeMap = Map;
  const NativeSet = Set;
  const setHas = Function.prototype.call.bind(Set.prototype.has);
  const setAdd = Function.prototype.call.bind(Set.prototype.add);
  const setDelete = Function.prototype.call.bind(Set.prototype.delete);
  const objectPrototype = Object.prototype;
  const arrayPrototype = Array.prototype;
  const bigintPrototype = BigInt.prototype;
  const bigintToString = ownDescriptor(bigintPrototype, "toString").value;
  const limitExceeded = "command receipt exceeds plain-data limits";
  const sparseArray = "command receipt array must be dense";
  const withoutToJSON = (value) => {
    for (let depth = 0; value !== null && depth < 128; ++depth) {
      if (nativeIsProxy(value) || ownDescriptor(value, "toJSON") !== undefined)
        return false;
      value = getPrototype(value);
    }
    return value === null;
  };
  const stableCommandJSON = () =>
    ownDescriptor(globalThis, "JSON")?.value === nativeJSON &&
    ownDescriptor(nativeJSON, "stringify")?.value === nativeStringify &&
    ownDescriptor(bigintPrototype, "toString")?.value === bigintToString &&
    withoutToJSON(bigintPrototype) && withoutToJSON(objectPrototype) &&
    withoutToJSON(arrayPrototype);
  function copyCommandPacket(packet) {
    const seen = new NativeMap(), active = new NativeSet();
    let remainingProperties = 65_536;
    function visit(value, depth = 0) {
      if (value === null || typeof value !== "object") {
        if (typeof value === "function" || typeof value === "symbol")
          throw new TypeError("command receipt must contain plain data");
        return value;
      }
      if (nativeIsProxy(value) || depth >= 128 || setHas(active, value))
        throw new TypeError("command receipt must contain acyclic plain data");
      if (seen.has(value)) return seen.get(value);
      if (seen.size >= 4096 || !withoutToJSON(value))
        throw new TypeError(limitExceeded);
      const prototype = getPrototype(value), array = nativeIsArray(value);
      if (prototype !== null && prototype !== (array ? arrayPrototype : objectPrototype))
        throw new TypeError("command receipt has a custom prototype");
      const copy = array ? [] : createObject(prototype);
      seen.set(value, copy);
      setAdd(active, value);
      const names = ownNames(value);
      remainingProperties -= names.length;
      if (remainingProperties < 0) throw new TypeError(limitExceeded);
      if (array) {
        const length = ownDescriptor(value, "length").value;
        if (length >= names.length) throw new TypeError(sparseArray);
        for (let i = 0; i < length; ++i)
          if (!ownDescriptor(value, nativeString(i)))
            throw new TypeError(sparseArray);
      }
      for (const name of names) {
        const field = ownDescriptor(value, name);
        if (!field || !("value" in field))
          throw new TypeError("command receipt must contain data properties");
        defineProperty(copy, name, { ...field, value: visit(field.value, depth + 1) });
      }
      setDelete(active, value);
      return copy;
    }
    const copy = visit(packet);
    // A printed copy should read like the receipt it was taken from. This
    // carries display only; a copy never gains extraction provenance.
    registerCommandEvidence.copyDisplay(copy, packet);
    return copy;
  }
  return {bigintToString, stableCommandJSON, copyCommandPacket};
}
