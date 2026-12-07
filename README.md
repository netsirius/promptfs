<div align="center">

# PromptFS

**Git-native prompt management. Version, deploy and canary your prompts like code.**

[![CI](https://github.com/netsirius/promptfs/actions/workflows/ci.yml/badge.svg)](https://github.com/netsirius/promptfs/actions/workflows/ci.yml)
[![License: MIT](https://img.shields.io/badge/license-MIT-blue.svg)](#license)
![Status: early development](https://img.shields.io/badge/status-early%20development-orange)

</div>

Prompts change behaviour as much as code does, yet most teams edit them in a dashboard
backed by someone else's database. PromptFS keeps every prompt in **your Git repository**,
reviewed in pull requests like any other change, and adds what a file format alone cannot:
**deciding which version each environment serves, and rolling a new one out gradually.**

- **Git is the only source of truth.** No database, nothing to migrate or back up. Every
  version is a commit; rolling back is a revert.
- **Deploys are declarative.** One YAML file says which Git ref serves `production` and
  which serves `staging`. Promoting a prompt is a merged pull request.
- **Canary and A/B built in.** Split traffic between versions by weight. The same user, or
  the same retried request, always lands on the same version.
- **One engine, everywhere.** A single Rust core parses, renders and routes. The same
  compiled code is meant to run in the server, inside your app through the SDKs, and in the
  browser via WebAssembly, so what you preview is exactly what your app sends.
- **Off your critical path.** SDKs render in-process from a synced bundle: no network hop
  per call, render variables never leave your process, and your app keeps serving if
  PromptFS is down.

## How it works

Prompts are Markdown files with YAML frontmatter and a Jinja2 body:

```markdown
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
```

Inputs are declared and typed, so a missing variable fails by name instead of rendering an
empty hole. `role()` and `history()` turn one file into a list of chat messages.

Deployments live next to them, in `.promptfs/deployments.yaml`:

```yaml
deployments:
  support/responder:
    environments:
      production:
        strategy: canary
        targets:
          - ref: "tags/v1.2.0"         # 90% of traffic
            weight: 90
          - ref: "heads/concise-tone"  # 10% try the new wording
            weight: 10
      staging:
        targets:
          - ref: "heads/main"
            weight: 100
```

Each request is hashed with a routing key (a user id, a trace id) into one of 10,000 fixed
buckets, and each version owns a slice of them. Assignment is sticky, and moving from 10% to
25% only reassigns the buckets at the edge: users already on the canary stay there.

```
your-repo/
├── .promptfs/deployments.yaml          which ref each environment serves
└── prompts/<namespace>/<name>.prompt.md
```

## No server required

PromptFS has no server to run unless you want one. Git is the store, and one CLI, `promptfs`,
does the rest:

```
your repo ──► promptfs bundle --env production ──► bundle.json ──► your app (SDK, in-process)
                 (in CI, or on your laptop)
```

1. `promptfs bundle` reads `deployments.yaml` and every active prompt version straight from
   the repository and writes one JSON file: the **bundle**.
2. You ship that file with your app, or publish it wherever your app can fetch it.
3. The SDK loads it and routes and renders inside your process. No network per call, and
   nothing of PromptFS on your critical path.

A server, `promptfs serve`, is optional. It adds what a file cannot do:

- **REST and MCP endpoints** for languages and tools with no SDK.
- **Live reload**: a Git webhook rebuilds the bundle and pushes it to running apps over
  Server-Sent Events, so a merged prompt change is served without redeploying.
- **The Alertmanager webhook**, so your monitoring can roll back a degrading canary on its own.

## Try it

The CLI works today, on any directory that follows the layout above.

```bash
git clone https://github.com/netsirius/promptfs && cd promptfs
cargo install --path crates/promptfs     # installs the `promptfs` binary

# Compile every prompt and validate deployments.yaml. Exits non-zero on any error: drop it into CI.
promptfs check path/to/your-repo

# Render a prompt exactly as an SDK will send it, as plain text or as chat messages.
echo '{"question": "How do I rotate my API key?", "tier": "pro"}' |
  promptfs render path/to/responder.prompt.md --vars-file - --messages
```

```json
[
  { "role": "system", "content": "You are a support agent for a pro customer. Answer briefly." },
  { "role": "user",   "content": "How do I rotate my API key?" }
]
```

## Bring the prompts you already have

```bash
promptfs import dotprompt prompts/*.prompt --namespace support   # Genkit / dotprompt
promptfs import prompty chat.prompty --namespace support         # Microsoft Prompty
promptfs import langfuse export.json                             # Langfuse prompt export
```

Each prompt is converted to this format and compiled before it is written. Settings, typed
inputs and chat roles carry over. Anything that cannot be converted exactly, such as a custom
Handlebars helper, is refused with its line number rather than rendered differently.

## Review prompt changes in pull requests

Add the action to a workflow and every pull request that touches a prompt gets one comment
(edited on each push) with what the change does, not only what it changed: the settings that
moved, each eval case's verdict before and after, and the rendered prompt diffed for the same
inputs. No server, no secrets, no model calls.

```yaml
on: pull_request
permissions:
  contents: read
  pull-requests: write
jobs:
  prompts:
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@v4
      - uses: netsirius/promptfs@main
```

The same review runs locally with `promptfs diff path/to/base-checkout path/to/your-repo`. A
complete example repository is in [`examples/support`](examples/support).

## Roadmap

PromptFS is in early development. The core engine, the CLI and both SDKs are built and
tested; the optional server is designed but not yet built. Every milestone ships something usable on its own.

| Milestone | Scope | Status |
|---|---|---|
| **v0.1 · Foundations** | Prompt format v1 (typed inputs, chat roles, config), weighted router with fixed buckets, `deployments.yaml`, the `promptfs` CLI (`check`, `render`, `bundle`), core built for wasm | Core and CLI done · Git ref resolution in progress |
| **v0.2 · Server** | Reads from bare Git repos, webhook-driven refresh, bundle distribution over SSE, cache, metrics and health checks | Planned |
| **v0.3 · Adoption** | Python SDK, MCP server, OpenTelemetry attribution, `eval.yaml` runner and a GitHub Action for pull requests, importers from other formats | Built except the MCP server |
| **v0.4 · Expansion** | TypeScript SDK on wasm, framework adapters, Studio UI with live preview, shared partials, rollback and promote from alerts, bundles on a CDN | TypeScript SDK, adapters (OpenAI, LangChain, LlamaIndex, Vercel AI SDK), `rollback` and `promote` built |

Progress is tracked in the [milestones](https://github.com/netsirius/promptfs/milestones).

## Design principles

A few decisions shape everything else, including the parts not yet built:

- **Not an LLM gateway.** PromptFS returns the rendered prompt, model and temperature; your
  app calls the provider. It never holds your provider keys in production.
- **Observable by default.** Every render result carries the Git ref and commit it came from, so
  any trace can be attributed to a prompt version.
- **Fast by construction.** Prompts are compiled once and rendered from a cached AST. The
  targets are under 5 ms p99 on the server and microseconds in-process.

The architecture, the invariants and the reasoning behind each decision are in
[`docs/architecture.md`](docs/architecture.md), [`docs/decisions.md`](docs/decisions.md) and
[`AGENTS.md`](AGENTS.md).

## Contributing

```bash
cargo test --workspace
cargo clippy --workspace -- -D warnings
cargo fmt --check
```

Read [`AGENTS.md`](AGENTS.md) before a non-trivial change: it lists the invariants every
contribution must keep.

## License

[MIT](Cargo.toml)
