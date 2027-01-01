// listKeys() is the list of stored keys. It also carries their types, sizes and the usage.
function installKeyList({defineProperty}) {
  const page = globalThis.listKeys;
  defineProperty(globalThis, "listKeys", {
    value: function listKeys(options) {
      const fields = page(options);
      const list = Object.assign([...fields.keys], fields);
      printing.display(list, () => fields);
      return list;
    },
    writable: true, enumerable: true, configurable: true,
  });
}