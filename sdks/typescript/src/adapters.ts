// What model SDKs take, from a render: plain objects, so the package depends on none of them
// (D-047). `config` from the frontmatter is passed as written (D-033) where the SDK reads the
// provider's own parameter names; overrides from the caller win over the prompt.

import type { Message, Result } from "./client.js";

/** The result's messages; a `render()` body is one user message, as in D-035. */
export function messagesOf(result: Result): Message[] {
  return result.messages ? [...result.messages] : [{ role: "user", content: result.body ?? "" }];
}

function settings(result: Result): Record<string, unknown> {
  const out: Record<string, unknown> = { ...result.config };
  if (result.model !== null) out.model = result.model;
  if (result.temperature !== null) out.temperature = result.temperature;
  return out;
}

/** `[{ role, content }]`, as OpenAI's Chat Completions and Responses APIs take them. */
export function openAIMessages(result: Result): { role: Message["role"]; content: string }[] {
  return messagesOf(result).map(({ role, content }) => ({ role, content }));
}

/** Arguments for `openai.chat.completions.create(...)`. */
export function openAIChatArgs(
  result: Result,
  overrides: Record<string, unknown> = {},
): Record<string, unknown> {
  return { ...settings(result), messages: openAIMessages(result), ...overrides };
}

/** Arguments for `openai.responses.create(...)`: the messages go in `input`. */
export function openAIResponsesArgs(
  result: Result,
  overrides: Record<string, unknown> = {},
): Record<string, unknown> {
  return { ...settings(result), input: openAIMessages(result), ...overrides };
}

/**
 * Settings for the Vercel AI SDK's `generateText` / `streamText`: `messages` and `temperature`.
 * The model is a provider object the caller builds, so it is not here; `result.model` names it.
 * `config` is left out because the AI SDK's option names differ from providers' own.
 */
export function aiSdkArgs(result: Result): {
  messages: { role: Message["role"]; content: string }[];
  temperature?: number;
} {
  const args: { messages: { role: Message["role"]; content: string }[]; temperature?: number } = {
    messages: openAIMessages(result),
  };
  if (result.temperature !== null) args.temperature = result.temperature;
  return args;
}
