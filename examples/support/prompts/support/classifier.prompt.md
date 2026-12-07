---
name: classifier
description: Sorts a support request into one queue.
model: gpt-4o-mini
temperature: 0
inputs:
  user_input: { type: string }
---
{{ role("system") }}
Classify the customer's request into exactly one queue: billing, shipping or technical.
Answer with the queue name only.
{{ role("user") }}
{{ user_input }}
