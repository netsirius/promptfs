/** Base class of every PromptFS error. A message names the prompt or input, never a value. */
export class PromptFSError extends Error {
  override name = "PromptFSError";
}

/** The bytes are not a bundle this SDK can serve: malformed, or a newer format. */
export class InvalidBundle extends PromptFSError {
  override name = "InvalidBundle";
}

/** The prompt has no deployment in this bundle's environment. */
export class PromptNotDeployed extends PromptFSError {
  override name = "PromptNotDeployed";
}

/** The prompt failed to compile when the bundle was built; other prompts still render. */
export class PromptBroken extends PromptFSError {
  override name = "PromptBroken";
}

/** The render failed: a missing or mistyped input, or a template error. Never carries a value. */
export class RenderFailed extends PromptFSError {
  override name = "RenderFailed";
}

const BY_KIND = { PromptNotDeployed, PromptBroken, RenderFailed } as const;

export type FailureKind = keyof typeof BY_KIND;

export function failure(kind: FailureKind, message: string): PromptFSError {
  return new (BY_KIND[kind] ?? PromptFSError)(message);
}
