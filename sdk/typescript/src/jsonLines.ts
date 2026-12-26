// Frame the native JSONL stdout stream on LF without altering JSON string contents.
import type { Readable } from "node:stream";

export async function* readJsonLines(input: Readable): AsyncGenerator<string> {
  const decoder = new TextDecoder("utf-8", { fatal: true, ignoreBOM: true });
  const pending: Buffer[] = [];
  // The process owner closes the pipe; returning early must not replace a
  // framing error with the stream iterator's implicit AbortError.
  for await (const chunk of input.iterator({ destroyOnReturn: false })) {
    const bytes: Buffer = chunk;
    let start = 0;
    for (let end = bytes.indexOf(0x0a); end !== -1; end = bytes.indexOf(0x0a, start)) {
      const piece = bytes.subarray(start, end);
      const line = pending.length === 0 ? piece : Buffer.concat([...pending, piece]);
      pending.length = 0;
      // Strip only an optional CR in the CRLF terminator.
      yield decoder.decode(line.at(-1) === 0x0d ? line.subarray(0, -1) : line);
      start = end + 1;
    }
    if (start < bytes.length) pending.push(bytes.subarray(start));
  }
  // Accept a final unterminated frame only when the upstream really reached EOF.
  if (input.readableEnded && pending.length > 0) {
    yield decoder.decode(pending.length === 1 ? pending[0]! : Buffer.concat(pending));
  }
}
