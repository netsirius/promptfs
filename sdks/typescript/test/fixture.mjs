// A hand-written bundle in the consumer-contract shape (architecture §5.3), shared by the Node
// and browser tests. Weights deliberately not 50/50, so a swapped slice is visible.

export const SECRET = "CARD-4111-1111-1111";

const STABLE = `---
name: classifier
model: gpt-4o-mini
temperature: 0.1
config:
  max_tokens: 64
inputs: [user_input]
---
{{ role("system") }}Classify.{{ role("user") }}{{ user_input }}`;

const CANARY = `---
name: classifier
inputs: [user_input]
---
CANARY {{ user_input }}`;

export function bundle({ time = 1_796_515_200, commit = "c0ffee" } = {}) {
  return JSON.stringify({
    format: 1,
    env: "production",
    version: `fnv1a64:${time.toString(16).padStart(16, "0")}`,
    from_commit: commit,
    from_commit_time: time,
    prompts: {
      "support/classifier": {
        strategy: "weighted",
        targets: [
          { ref: "tags/v1.2.0", weight: 9, commit: "aaa", blob: "b1", source: STABLE },
          { ref: "heads/exp", weight: 1, commit: "bbb", blob: "b2", source: CANARY },
        ],
      },
      "support/broken": {
        error: { file: "prompts/support/broken.prompt.md", line: 5, message: "boom" },
      },
    },
  });
}
