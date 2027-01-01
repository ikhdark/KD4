// UTF-8 subset of the WHATWG Encoding API. V8 itself installs no TextEncoder or
// TextDecoder, yet cells reach for them to count or produce exact UTF-8 bytes.
// The native callbacks convert; lone surrogates encode as U+FFFD, and decoding
// follows the standard's maximal-subpart replacement. This file owns arguments,
// labels, BOM, fatal and streaming rules.
((encodeUtf8, encodeUtf8Into, decodeUtf8, incompleteTail) => {
  // WebIDL dictionaries accept undefined/null as empty; other primitives fail.
  const dictionary = (value, name) => {
    if (value === undefined || value === null) return {};
    if (typeof value !== "object" && typeof value !== "function")
      throw new TypeError(`${name} must be an object`);
    return value;
  };

  class TextEncoder {
    get encoding() {
      return "utf-8";
    }

    encode(input = "") {
      return encodeUtf8(`${input}`);
    }

    // Writes only whole characters; `read` counts UTF-16 units consumed.
    encodeInto(source, destination) {
      const string = `${source}`;
      if (!(destination instanceof Uint8Array))
        throw new TypeError("TextEncoder.encodeInto destination must be a Uint8Array");
      return encodeUtf8Into(string, destination);
    }
  }

  const UTF8_LABELS = new Set([
    "unicode-1-1-utf-8",
    "unicode11utf8",
    "unicode20utf8",
    "utf-8",
    "utf8",
    "x-unicode20utf8",
  ]);

  class TextDecoder {
    #fatal;
    #ignoreBOM;
    #doNotFlush = false;
    #bomSeen = false;
    // The incomplete character that ended the previous streamed chunk.
    #pending = new Uint8Array(0);

    constructor(label = "utf-8", options = undefined) {
      const name = `${label}`
        .replace(/^[\t\n\f\r ]+|[\t\n\f\r ]+$/g, "")
        .replace(/[A-Z]/g, (c) => String.fromCharCode(c.charCodeAt(0) + 32));
      // WebIDL converts every argument, options included, before the label lookup.
      const settings = dictionary(options, "TextDecoder options");
      this.#fatal = Boolean(settings.fatal);
      this.#ignoreBOM = Boolean(settings.ignoreBOM);
      if (!UTF8_LABELS.has(name))
        throw new RangeError(
          `TextDecoder: unsupported encoding "${label}"; only UTF-8 is available`,
        );
    }

    get encoding() {
      return "utf-8";
    }

    get fatal() {
      return this.#fatal;
    }

    get ignoreBOM() {
      return this.#ignoreBOM;
    }

    decode(input = undefined, options = undefined) {
      let bytes;
      if (input === undefined) bytes = new Uint8Array(0);
      else if (input instanceof ArrayBuffer) bytes = new Uint8Array(input);
      else if (ArrayBuffer.isView(input))
        bytes = new Uint8Array(input.buffer, input.byteOffset, input.byteLength);
      else
        throw new TypeError(
          "TextDecoder.decode input must be an ArrayBuffer or ArrayBuffer view",
        );
      const stream = Boolean(dictionary(options, "decode options").stream);
      // A call after a flushing one starts a new stream.
      if (!this.#doNotFlush) {
        this.#bomSeen = false;
      } else if (this.#pending.length) {
        const queued = new Uint8Array(this.#pending.length + bytes.length);
        queued.set(this.#pending);
        queued.set(bytes, this.#pending.length);
        bytes = queued;
      }
      const end = bytes.length - (stream ? incompleteTail(bytes) : 0);
      this.#pending = bytes.slice(end);
      const text = decodeUtf8(bytes.subarray(0, end), this.#fatal);
      // Fatal decode abandons the old stream and any unread bytes.
      this.#doNotFlush = stream && text !== undefined;
      if (text === undefined)
        throw new TypeError("TextDecoder: the encoded data is not valid UTF-8");
      if (this.#ignoreBOM || this.#bomSeen || text === "") return text;
      this.#bomSeen = true;
      return text[0] === "\uFEFF" ? text.slice(1) : text;
    }
  }

  for (const [name, value] of [
    ["TextEncoder", TextEncoder],
    ["TextDecoder", TextDecoder],
  ]) {
    Object.defineProperty(value.prototype, Symbol.toStringTag, {
      value: name,
      configurable: true,
    });
    Object.defineProperty(globalThis, name, {
      value,
      writable: true,
      configurable: true,
    });
  }
})
