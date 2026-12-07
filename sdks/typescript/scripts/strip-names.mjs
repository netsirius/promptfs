// Drops the `name` custom section (function names for stack traces, ~half the module) from a
// .wasm file. Done after wasm-bindgen, which needs `target_features`, a section that cargo's
// `strip = true` would remove along with names. A wasm-opt stand-in that adds no dependency.
import { readFileSync, writeFileSync } from "node:fs";

const path = process.argv[2];
const bytes = readFileSync(path);
const kept = [bytes.subarray(0, 8)]; // magic number + version
let offset = 8;

function leb128(at) {
  let value = 0;
  let shift = 0;
  let byte;
  do {
    byte = bytes[at++];
    value += (byte & 0x7f) * 2 ** shift;
    shift += 7;
  } while (byte & 0x80);
  return [value, at];
}

while (offset < bytes.length) {
  const start = offset;
  const id = bytes[offset];
  const [size, payload] = leb128(offset + 1);
  offset = payload + size;
  if (id === 0) {
    const [nameLength, nameStart] = leb128(payload);
    const name = bytes.subarray(nameStart, nameStart + nameLength).toString("utf8");
    if (name === "name") continue;
  }
  kept.push(bytes.subarray(start, offset));
}
writeFileSync(path, Buffer.concat(kept));
