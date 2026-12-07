# promptfs

Git-managed prompts, rendered in your own process. The PromptFS core — the same Rust code the
`promptfs` CLI and the optional server run — compiled to WebAssembly, for Node and browsers.

The SDK holds a **bundle** (one environment's deployments plus every active prompt version) in
memory. A render is a lookup, a canary pick and a template render: no network per call, your
variables never leave your process, and your app keeps serving while PromptFS is down.

```sh
npm install promptfs
```

No PromptFS server is needed. The bundle is a file your CI builds from the prompt repository:

```sh
promptfs bundle --env production --out promptfs.bundle.json
```

## Node

```ts
import { Client, withRoutingKey } from "promptfs";

// Read once at startup: a missing or invalid bundle fails here, never on the first request.
const client = Client.fromFile("promptfs.bundle.json");

const p = client.render("support/classifier", { user_input: msg, customer_tier: "gold" });
p.body;          // the rendered prompt
p.model;         // advisory settings from the frontmatter: model, temperature, config
p.resolvedRef;   // which version answered: "tags/v1.2.0"
p.commit;        // and the commit it resolved to

const chat = client.renderMessages("support/classifier", { user_input: msg });
chat.messages;   // [{ role: "system", content }, { role: "user", content }]
```

The module is instantiated synchronously on import, so a `Client` can be built at once.

## Browsers, Deno, Bun, edge runtimes

```ts
import { init, Client } from "promptfs";
import { trace } from "@opentelemetry/api"; // optional

await init(); // compiles the .wasm once; must resolve before the first Client
const client = new Client(await (await fetch("/promptfs.bundle.json")).text(), {
  opentelemetry: trace,
});
```

`init()` with no argument fetches `promptfs_wasm_bg.wasm` next to the module, which Vite, webpack 5
and similar bundlers copy for you. Pass a URL, a `Response` or the bytes to override.

## Canary routing and the routing key

A deployment can split traffic between versions by weight. The split is seeded by a **routing
key**, so the same key always gets the same version and a retry is consistent. The SDK derives it
in this order:

1. `{ routingKey }` passed to the render;
2. the active OpenTelemetry trace id;
3. on Node, the key set with `withRoutingKey(key, fn)`, which survives `await`s;
4. otherwise a random key, with one warning.

## Errors

Every error is a `PromptFSError`. A message names the prompt or the missing input, never a value.

| Class | When |
|---|---|
| `InvalidBundle` | At construction or `load`: not a bundle, or a newer format than this SDK reads |
| `PromptNotDeployed` | The prompt has no deployment in this environment |
| `PromptBroken` | The prompt failed to compile when the bundle was built. Others still render |
| `RenderFailed` | A missing or mistyped input, or a template error |

## With your model SDK

The adapters return plain objects, so the package depends on no model SDK.

```ts
import { aiSdkArgs, openAIChatArgs, openAIResponsesArgs } from "promptfs";

const p = client.renderMessages("support/classifier", { user_input: msg });

await openai.chat.completions.create(openAIChatArgs(p));      // model, temperature, config, messages
await openai.responses.create(openAIResponsesArgs(p));        // the same, with messages as `input`
await generateText({ model: openai(p.model!), ...aiSdkArgs(p) }); // Vercel AI SDK
```

A setting you pass wins over the prompt: `openAIChatArgs(p, { temperature: 0 })`.

## Updating the bundle

`client.load(bytes)` swaps in a newer bundle and returns `true`; an older or equal one is refused
(`false`), so a late delivery never rolls you back. `client.reload()` re-reads the file given to
`fromFile`.

## Telemetry

If your app uses OpenTelemetry, each render puts the `promptfs.*` attributes (prompt, environment,
ref, commit, source oid, bundle) on the active span and adds a `promptfs.exposure` event. The SDK
never configures an exporter and never records variables or rendered text. `client.feedback(name,
value)` adds a GenAI `gen_ai.evaluation.result` event. Switch off with `PROMPTFS_TELEMETRY=off` and
`PROMPTFS_EXPOSURE_EVENTS=off` (Node), or `{ opentelemetry: false }` / `{ exposureEvents: false }`.
`spanAttributes` adds your own attributes; `onRender(listener)` is called with each result and its
duration in ms.

## Developing

Needs Rust with the `wasm32-unknown-unknown` target and `wasm-bindgen-cli` at the version
`crates/promptfs-wasm` pins (0.2.130).

```sh
npm ci
npm run build          # cargo → wasm-bindgen → tsc
npm test               # node --test
npm run test:browser   # the same checks' essentials in headless Chromium
node examples/node.mjs
```

Design and rejected alternatives: `docs/decisions.md`, D-043.
