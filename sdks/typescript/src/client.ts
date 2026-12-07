/**
 * The runtime-independent client: bundle lifecycle, routing key, telemetry.
 *
 * Rendering itself happens in the wasm core. Nothing here turns a prompt into text
 * (invariant 8), and nothing here ever sends render variables anywhere (invariant 2).
 * `node.ts` and `browser.ts` give this class what differs between runtimes: a context for the
 * routing key, how to warn, how to find OpenTelemetry.
 */

import { Bundle } from "../wasm/promptfs_wasm.js";
import { failure, InvalidBundle, type FailureKind, PromptFSError } from "./errors.js";
import * as telemetry from "./telemetry.js";
import type { Attributes, TelemetrySettings, TraceApi } from "./telemetry.js";

export type Role = "system" | "user" | "assistant";

export interface Message {
  readonly role: Role;
  readonly content: string;
}

/** Bundle JSON as bytes, or as text. */
export type BundleData = Uint8Array | string;

/** Template variables. Crosses into the core as JSON, so values must be JSON-serializable. */
export type Variables = Record<string, unknown>;

export interface RenderOptions {
  /** Seeds canary weighting. Stable across a retry. Derived when absent (invariant 4). */
  routingKey?: string;
  /**
   * Select a segment of a `strategy: match` deployment, e.g. `{ plan: "pro" }` (D-048). Like
   * the variables, they never leave the process and are never logged.
   */
  routingAttributes?: Readonly<Record<string, string>>;
}

/** A listener receives each result and how long the render took, in ms. Never the variables. */
export type Listener = (result: Result, elapsedMs: number) => void;

export interface ClientOptions {
  /** Extra span attributes computed from each result, e.g. a tenant id. */
  spanAttributes?: (result: Result) => Attributes;
  /**
   * The `trace` export of `@opentelemetry/api`, or `false` to emit nothing. On Node the SDK
   * finds the package itself when it is installed; in a browser, pass it.
   */
  opentelemetry?: TraceApi | false;
  /** Whether to add a `promptfs.exposure` event to the span. Default true. */
  exposureEvents?: boolean;
}

/** What differs between Node and the browser. Internal. */
export interface Platform {
  contextKey(): string | undefined;
  randomKey(): string;
  warn(message: string): void;
  trace: TraceApi | undefined;
  telemetryEnabled: boolean;
  exposureEventsEnabled: boolean;
}

interface RawResult {
  prompt: string;
  environment: string;
  body: string | null;
  messages: Message[] | null;
  model: string | null;
  temperature: number | null;
  config: Record<string, unknown>;
  resolved_ref: string;
  commit: string;
  source_oid: string;
  bundle_version: string;
  source: string;
  attributes: [string, string][];
}

type Envelope = { ok: RawResult } | { error: { kind: FailureKind; message: string } };

/** One render. `resolvedRef` and `commit` say which version produced it (invariant 4). */
export class Result {
  readonly prompt: string;
  readonly environment: string;
  /** The rendered string, from `render`. `null` from `renderMessages`. */
  readonly body: string | null;
  /** The chat messages, from `renderMessages`. `null` from `render`. */
  readonly messages: readonly Message[] | null;
  readonly model: string | null;
  readonly temperature: number | null;
  /** Every other model setting from the frontmatter, as written (D-033). */
  readonly config: Readonly<Record<string, unknown>>;
  readonly resolvedRef: string;
  readonly commit: string;
  /** The prompt file's Git blob id: equal across refs exactly when the file is. */
  readonly sourceOid: string;
  readonly bundleVersion: string;
  /** The deployment's `experiment:` name, when it has one (D-048). */
  readonly experiment: string | null;
  /** The raw prompt file. An escape hatch with no guarantees past this point. */
  readonly source: string;
  readonly #attributes: readonly [string, string][];

  /** @internal */
  constructor(raw: RawResult) {
    this.prompt = raw.prompt;
    this.environment = raw.environment;
    this.body = raw.body;
    this.messages = raw.messages && Object.freeze(raw.messages.map((m) => Object.freeze(m)));
    this.model = raw.model;
    this.temperature = raw.temperature;
    this.config = Object.freeze(raw.config);
    this.resolvedRef = raw.resolved_ref;
    this.commit = raw.commit;
    this.sourceOid = raw.source_oid;
    this.bundleVersion = raw.bundle_version;
    this.experiment = raw.attributes.find(([name]) => name === "promptfs.experiment")?.[1] ?? null;
    this.source = raw.source;
    this.#attributes = raw.attributes;
    Object.freeze(this);
  }

  /** The `promptfs.*` attributes, for a span you create after the render (D-038). */
  attributes(): Record<string, string> {
    return Object.fromEntries(this.#attributes);
  }
}

const encoder = new TextEncoder();

function parseBundle(data: BundleData): Bundle {
  const bytes = typeof data === "string" ? encoder.encode(data) : data;
  try {
    return Bundle.fromJson(bytes);
  } catch (error) {
    throw new InvalidBundle(error instanceof Error ? error.message : String(error));
  }
}

/**
 * Renders prompts from a bundle held in memory.
 *
 * The bundle is parsed once, at construction: an invalid bundle fails at startup, never on the
 * first render. After that a render never fails because PromptFS is unreachable (D-010).
 */
export class BaseClient {
  #bundle: Bundle;
  readonly #listeners: Listener[] = [];
  readonly #spanAttributes: ((result: Result) => Attributes) | undefined;
  readonly #platform: Platform;
  readonly #telemetry: TelemetrySettings;
  #warnedRandomKey = false;

  /** @internal Use the `Client` of the entry point for your runtime. */
  constructor(data: BundleData, options: ClientOptions, platform: Platform) {
    this.#bundle = parseBundle(data);
    this.#spanAttributes = options.spanAttributes;
    this.#platform = platform;
    const trace = options.opentelemetry === false ? undefined : (options.opentelemetry ?? platform.trace);
    this.#telemetry = {
      trace,
      enabled: options.opentelemetry !== false && platform.telemetryEnabled,
      exposureEvents: (options.exposureEvents ?? true) && platform.exposureEventsEnabled,
    };
  }

  get environment(): string {
    return this.#bundle.environment;
  }

  get bundleVersion(): string {
    return this.#bundle.version;
  }

  /**
   * Swaps in a new bundle if it is newer than the one being served (D-034).
   *
   * Returns whether it was swapped. JS runs one render at a time per thread, so a render never
   * sees half a swap; the old bundle's memory is freed when it is garbage collected.
   */
  load(data: BundleData): boolean {
    const candidate = parseBundle(data);
    if (!this.#bundle.isSupersededBy(candidate)) {
      candidate.free();
      return false;
    }
    this.#bundle = candidate;
    return true;
  }

  /** Registers a listener called after every successful render. */
  onRender(listener: Listener): Listener {
    this.#listeners.push(listener);
    return listener;
  }

  /** Renders `prompt` as one string. */
  render(prompt: string, variables: Variables = {}, options: RenderOptions = {}): Result {
    return this.#render(prompt, variables, options, false);
  }

  /** Renders `prompt` as chat messages, split on its `role()` calls (D-035). */
  renderMessages(prompt: string, variables: Variables = {}, options: RenderOptions = {}): Result {
    return this.#render(prompt, variables, options, true);
  }

  /**
   * Records a score or an outcome on the current span, as an OpenTelemetry GenAI evaluation
   * event. Your backend groups it by the version stamped on the same trace.
   */
  feedback(name: string, value: number | boolean | string): void {
    telemetry.feedback(this.#telemetry, name, value);
  }

  #render(prompt: string, variables: Variables, options: RenderOptions, messages: boolean): Result {
    // ponytail: variables cross into the core as JSON, as in the Python SDK. Microseconds for a
    // prompt's inputs; passing a JS object through serde-wasm-bindgen is the upgrade if needed.
    const payload = JSON.stringify(variables);
    const key = options.routingKey || this.#deriveKey();
    const started = performance.now();
    const attributes = options.routingAttributes ? JSON.stringify(options.routingAttributes) : "";
    const envelope = JSON.parse(
      this.#bundle.render(prompt, key, payload, messages, attributes),
    ) as Envelope;
    const elapsedMs = performance.now() - started;
    if ("error" in envelope) throw failure(envelope.error.kind, envelope.error.message);
    const result = new Result(envelope.ok);
    telemetry.stamp(this.#telemetry, result.attributes(), this.#extraAttributes(result), elapsedMs);
    for (const listener of [...this.#listeners]) {
      try {
        listener(result, elapsedMs);
      } catch {
        // a listener must never fail a render
      }
    }
    return result;
  }

  #deriveKey(): string {
    // Order is invariant 4: explicit, then the trace id, then the context, then random.
    const fromTrace = telemetry.currentTraceId(this.#telemetry.trace);
    if (fromTrace) return fromTrace;
    const fromContext = this.#platform.contextKey();
    if (fromContext) return fromContext;
    if (!this.#warnedRandomKey) {
      this.#warnedRandomKey = true;
      this.#platform.warn(
        "promptfs: no routing key, no OpenTelemetry trace and no withRoutingKey(); " +
          "using a random key, so a retry may get another version",
      );
    }
    return this.#platform.randomKey();
  }

  #extraAttributes(result: Result): Attributes {
    if (!this.#spanAttributes) return {};
    try {
      return { ...this.#spanAttributes(result) };
    } catch {
      return {};
    }
  }
}

export { PromptFSError };
