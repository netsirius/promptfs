/**
 * OpenTelemetry, used only if the application already has it. See D-038 and D-043.
 *
 * The SDK talks to the OpenTelemetry *API* alone and never configures an exporter: if the
 * application set up OpenTelemetry, the attributes reach its backend; if it did not, every call
 * here is a no-op. Telemetry can never fail a render.
 */

export const EXPOSURE_EVENT = "promptfs.exposure";
export const RENDER_DURATION = "promptfs.render.duration_ms";
export const EVALUATION_EVENT = "gen_ai.evaluation.result";

const INVALID_TRACE_ID = "00000000000000000000000000000000";

export type AttributeValue = string | number | boolean;
export type Attributes = Record<string, AttributeValue>;

/** The slice of `@opentelemetry/api`'s `trace` this SDK uses, so the package is optional. */
export interface TraceApi {
  getActiveSpan(): SpanLike | undefined;
}

export interface SpanLike {
  isRecording(): boolean;
  spanContext(): { traceId: string };
  setAttributes(attributes: Attributes): unknown;
  addEvent(name: string, attributes?: Attributes): unknown;
}

export interface TelemetrySettings {
  trace: TraceApi | undefined;
  enabled: boolean;
  exposureEvents: boolean;
}

/** The active trace id as 32 hex digits, or undefined. Used as the routing key (D-011). */
export function currentTraceId(trace: TraceApi | undefined): string | undefined {
  try {
    const traceId = trace?.getActiveSpan()?.spanContext().traceId;
    return traceId && traceId !== INVALID_TRACE_ID ? traceId : undefined;
  } catch {
    return undefined;
  }
}

function recordingSpan(settings: TelemetrySettings): SpanLike | undefined {
  if (!settings.enabled) return undefined;
  const span = settings.trace?.getActiveSpan();
  return span?.isRecording() ? span : undefined;
}

/** Puts the version on the current span and records the exposure. */
export function stamp(
  settings: TelemetrySettings,
  attributes: Record<string, string>,
  extra: Attributes,
  elapsedMs: number,
): void {
  try {
    const span = recordingSpan(settings);
    if (!span) return;
    span.setAttributes(attributes);
    if (Object.keys(extra).length > 0) span.setAttributes(extra);
    if (settings.exposureEvents) {
      span.addEvent(EXPOSURE_EVENT, { ...attributes, [RENDER_DURATION]: elapsedMs });
    }
  } catch {
    // telemetry must never fail a render
  }
}

export function feedback(
  settings: TelemetrySettings,
  name: string,
  value: number | boolean | string,
): void {
  try {
    const span = recordingSpan(settings);
    if (!span) return;
    const attributes: Attributes = { "gen_ai.evaluation.name": name };
    if (typeof value === "number") {
      attributes["gen_ai.evaluation.score.value"] = value;
    } else {
      attributes["gen_ai.evaluation.score.label"] = String(value).toLowerCase();
    }
    span.addEvent(EVALUATION_EVENT, attributes);
  } catch {
    // telemetry must never fail a render
  }
}
