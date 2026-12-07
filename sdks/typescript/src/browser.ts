/**
 * PromptFS for browsers, Deno, Bun and edge runtimes: Git-managed prompts, rendered in the
 * page's own process.
 *
 *     import { init, Client } from "promptfs";
 *     import { trace } from "@opentelemetry/api"; // optional
 *
 *     await init();
 *     const client = new Client(await (await fetch("/promptfs.bundle.json")).text(), {
 *       opentelemetry: trace,
 *     });
 *
 * A browser compiles WebAssembly asynchronously, so `init()` must resolve once before the first
 * `Client`. There is no implicit routing-key context here: pass `routingKey`, or have a trace.
 */

import wasmInit from "../wasm/promptfs_wasm.js";
import { BaseClient, type BundleData, type ClientOptions, type Platform } from "./client.js";

/** Where the `.wasm` comes from. Declared here so the public types never reach the generated ones. */
export type WasmSource = RequestInfo | URL | Response | BufferSource | WebAssembly.Module;

let ready: Promise<void> | undefined;
let initialized = false;

/**
 * Instantiates the core. Idempotent. With no argument it fetches the `.wasm` file next to this
 * module, which bundlers that understand `new URL(…, import.meta.url)` (Vite, webpack 5,
 * esbuild with a loader) copy for you; pass a URL, a `Response` or the bytes to override.
 */
export function init(wasm?: WasmSource | Promise<WasmSource>): Promise<void> {
  ready ??= wasmInit(wasm === undefined ? undefined : { module_or_path: wasm }).then(() => {
    initialized = true;
  });
  return ready;
}

const browserPlatform: Platform = {
  contextKey: () => undefined,
  randomKey: () => crypto.randomUUID().replaceAll("-", ""),
  warn: (message) => console.warn(message),
  trace: undefined,
  telemetryEnabled: true,
  exposureEventsEnabled: true,
};

export class Client extends BaseClient {
  /** Builds a client from bundle bytes or JSON text. Call `init()` first. */
  constructor(data: BundleData, options: ClientOptions = {}) {
    if (!initialized) {
      throw new TypeError("promptfs: await init() before constructing a Client");
    }
    super(data, options, browserPlatform);
  }
}

export * from "./exports.js";
