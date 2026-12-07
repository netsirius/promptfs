/**
 * PromptFS for Node: Git-managed prompts, rendered in your own process.
 *
 *     import { Client } from "promptfs";
 *
 *     const client = Client.fromFile("promptfs.bundle.json");
 *     const p = client.render("support/classifier", { user_input: msg });
 *     p.body, p.model, p.resolvedRef, p.commit;
 *
 * The compiled Rust core does the routing and the rendering, as WebAssembly: the same code the
 * PromptFS server runs. The module is instantiated synchronously on import, so a `Client` can
 * be built at once.
 */

import { AsyncLocalStorage } from "node:async_hooks";
import { randomUUID } from "node:crypto";
import { readFileSync } from "node:fs";
import { createRequire } from "node:module";
import { initSync } from "../wasm/promptfs_wasm.js";
import { BaseClient, type BundleData, type ClientOptions, type Platform } from "./client.js";
import type { TraceApi } from "./telemetry.js";

initSync({ module: readFileSync(new URL("../wasm/promptfs_wasm_bg.wasm", import.meta.url)) });

const routingKeys = new AsyncLocalStorage<string>();

/**
 * Runs `fn` with `key` as the routing key of every render inside it, across `await`s. Used when
 * there is no OpenTelemetry trace to take the key from.
 */
export function withRoutingKey<T>(key: string, fn: () => T): T {
  return routingKeys.run(key, fn);
}

function findOpenTelemetry(): TraceApi | undefined {
  try {
    const api = createRequire(import.meta.url)("@opentelemetry/api") as { trace: TraceApi };
    return api.trace;
  } catch {
    return undefined; // the application does not use OpenTelemetry
  }
}

function switchedOn(variable: string): boolean {
  return (process.env[variable] ?? "on").toLowerCase() !== "off";
}

function nodePlatform(): Platform {
  return {
    contextKey: () => routingKeys.getStore(),
    randomKey: () => randomUUID().replaceAll("-", ""),
    warn: (message) => process.emitWarning(message, "PromptFSWarning"),
    trace: findOpenTelemetry(),
    // Read per client, so a test or a process manager can switch them before construction.
    telemetryEnabled: switchedOn("PROMPTFS_TELEMETRY"),
    exposureEventsEnabled: switchedOn("PROMPTFS_EXPOSURE_EVENTS"),
  };
}

export class Client extends BaseClient {
  #path: string | URL | undefined;

  /** Builds a client from bundle bytes or JSON text. Throws `InvalidBundle` at once. */
  constructor(data: BundleData, options: ClientOptions = {}) {
    super(data, options, nodePlatform());
  }

  /** Reads the bundle file once, here: a missing or invalid file fails at startup. */
  static fromFile(path: string | URL, options: ClientOptions = {}): Client {
    const client = new Client(readFileSync(path), options);
    client.#path = path;
    return client;
  }

  /** Re-reads the bundle file given to `fromFile` and swaps it in if newer. */
  reload(): boolean {
    if (this.#path === undefined) throw new TypeError("this client was built from data; use load()");
    return this.load(readFileSync(this.#path));
  }
}

export * from "./exports.js";
