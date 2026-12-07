# Example prompt repository

A complete repository in the layout PromptFS reads: two prompts, their eval cases, and the
deployments file with a 90/10 canary. CI runs the GitHub Action against it on every push.

```bash
promptfs check examples/support          # compile every prompt, validate deployments.yaml
promptfs eval examples/support           # run the cases offline
echo '{"question": "Hi", "tier": "pro"}' |
  promptfs render examples/support/prompts/support/responder.prompt.md --vars-file - --messages
```

The refs in `deployments.yaml` (`tags/v1.2.0`, `heads/concise-tone`) are illustrative: in a real
repository they name tags and branches, and `promptfs bundle` reads each prompt at its ref.
