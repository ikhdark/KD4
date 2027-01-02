// What text() prints: every argument, images as images, and results that have a display of their own.
// At the end of a cell it also prints such a result if the script left it out.
const maxPrintedImages = 16;
const maxScannedBlocks = 4096;
let printing;

function installPrinting({ownDescriptor, nativeIsArray, defineProperty}) {
  const printText = globalThis.text, printImage = globalThis.image, isProxy = globalThis.__codex_is_proxy;
  const own = (value, name) => ownDescriptor(value, name)?.value;
  const displays = new WeakMap(), partOf = new WeakMap(), unprinted = new Set(), asAsked = new Set();

  const isImage = value => {
    if (value === null || typeof value !== "object" || isProxy(value) || nativeIsArray(value)) return false;
    const url = own(value, "image_url");
    return typeof url === "string" ? /^data:/i.test(url)
      : own(value, "type") === "image" && typeof own(value, "data") === "string";
  };
  const shownAsImage = ({type, mimeType, mime_type}) => ({type, mimeType: mimeType ?? mime_type, shown_as_image: true});
  // The images of a tool result, and what is left of it to print as text.
  const withImages = value => {
    if (value === null || typeof value !== "object" || isProxy(value)) return;
    if (isImage(value)) {
      const {image_url, detail, data, type, mimeType, mime_type, _meta, output_hint, ...rest} = value;
      return {images: [value], parts: [...(typeof output_hint === "string" ? [output_hint] : []),
        ...(Object.keys(rest).length ? [rest] : [])]};
    }
    const content = nativeIsArray(value) ? value : own(value, "content");
    if (!nativeIsArray(content) || content.length > maxScannedBlocks || !content.some(isImage)) return;
    const blocks = content.map(block => isImage(block) ? shownAsImage(block) : block);
    return {images: content.filter(isImage), parts: [nativeIsArray(value) ? blocks : {...value, content: blocks}]};
  };
  const print = value => {
    unprinted.delete(partOf.get(value) ?? value);
    const shown = displays.get(value)?.();
    if (shown !== undefined) return printText(shown);
    const split = withImages(value);
    if (!split) return printText(value);
    for (const image of split.images.slice(0, maxPrintedImages)) {
      try { printImage(image); }
      catch (error) { printText("image not shown: " + error.message); }
    }
    for (const part of split.parts) printText(part);
    if (split.images.length > maxPrintedImages)
      printText((split.images.length - maxPrintedImages) + " more images not shown");
  };
  // rows.forEach(text) passes the index and the whole array as well, and
  // text(value, null, 2) is the argument list of JSON.stringify.
  const onlyFirst = args => args.length === 3 && (args[1] == null ? typeof args[2] === "number" :
    Number.isSafeInteger(args[1]) && nativeIsArray(args[2]) && args[2][args[1]] === args[0]);
  defineProperty(globalThis, "text", {
    value: function text(...args) {
      if (!args.length) printText();
      else for (const value of onlyFirst(args) ? [args[0]] : args) print(value);
    },
    writable: true, enumerable: true, configurable: true,
  });

  printing = {
    // `render` returns what to print for `value`.
    display: (value, render) => { displays.set(value, render); },
    // Printed at the end of the cell, unless the script prints it or one of its parts. One that says
    // no more than that everything went as asked is not worth holding back an answer.
    expect: (value, parts, wentAsAsked) => {
      unprinted.add(value);
      if (wentAsAsked) asAsked.add(value);
      for (const part of parts) partOf.set(part, value);
    },
    answered: () => { for (const value of asAsked) unprinted.delete(value); },
  };
  atCellEnd(() => { for (const value of [...unprinted]) print(value); });
}