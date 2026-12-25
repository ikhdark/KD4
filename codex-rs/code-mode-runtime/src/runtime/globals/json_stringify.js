// JSON.stringify for cells: a BigInt becomes its exact integer digits instead of an error.
// Native JSON results carry integers outside the safe range as BigInt. The output
// projector has already captured the engine's own function and keeps its own rules.
(() => {
  const native = JSON.stringify;
  const {rawJSON} = JSON;
  const {apply} = Reflect;
  const isArray = Array.isArray;
  const digits = Function.prototype.call.bind(BigInt.prototype.toString);
  const exact = item => typeof item === "bigint" ? rawJSON(digits(item)) : item;
  const refusal = "Do not know how to serialize a BigInt";
  const {stringify} = {
    stringify(value, replacer, space) {
      // The caller's function sees every BigInt first, so its own conversion wins.
      if (typeof replacer === "function")
        return native(value, function (key, item) { return exact(apply(replacer, this, [key, item])); }, space);
      try {
        return native(value, replacer, space);
      } catch (error) {
        // A property list and a converting function cannot be combined.
        if (error?.message !== refusal || isArray(replacer)) throw error;
        return native(value, (_key, item) => exact(item), space);
      }
    },
  };
  Object.defineProperty(JSON, "stringify", {value: stringify, writable: true, configurable: true});
})();