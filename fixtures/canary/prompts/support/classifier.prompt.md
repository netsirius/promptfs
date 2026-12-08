---
name: classifier
description: Sorts a support request into one queue.
model: gpt-4o-mini
temperature: 0.1
inputs: [user_input]
---
Classify: {{ user_input }}
