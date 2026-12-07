---
name: responder
description: Answers support questions.
model: gpt-4o-mini
temperature: 0.2
inputs:
  question: { type: string }
  tier:     { type: string, default: "free" }
  turns:    { type: array, default: [] }
---
{{ role("system") }}
You are a support agent for a {{ tier }} customer. Answer briefly.
{{ history(turns) }}
{{ role("user") }}
{{ question }}
