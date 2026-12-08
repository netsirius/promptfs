# Decision log

Append-only. One entry per decision that had a **rejected alternative someone will propose
again**. A rule already stated with its reason in [`AGENTS.md`](../AGENTS.md) does not need an
entry here; this file exists for what was considered and discarded, because that is the part
that gets re-litigated.

Every entry carries a *would invalidate this* line. A decision without one is dogma.

Scope: PromptFS the product — architecture, technology, contracts. Nothing about process.

---

## D-001 · No database, ever

**Date:** 2026-08-20 · **Status:** accepted · **Touches:** invariant 1

Git is the only source of truth. The server's bare clones and the SDKs' bundles are derived
caches, rebuildable from Git alone and disposable.

**Rejected:** Postgres or SQLite for metadata, render history or cache persistence. It is the
obvious reflex the first time something needs to be "remembered".

**Why:** the product is *Git-native prompt management*. A database re-creates the thing teams
already have — a second source of truth that drifts from the repo, needs migrations, backups
and a schema, and turns a stateless binary into an operational burden.

**Would invalidate this:** a required feature genuinely unrepresentable in Git. Analytics and
audit are not — they belong in the caller's observability stack, not in ours.

---

## D-002 · `minijinja`, and autoescape explicitly off

**Date:** 2026-08-20 · **Status:** accepted · **Touches:** invariant 3

**Rejected:** `tera` and `handlebars` for the engine. Rejected separately: relying on
minijinja's extension-based autoescape defaults rather than setting the callback.

**Why:** minijinja is by Jinja2's own author, has no heavy dependencies and is small enough to
ship inside a customer's process. On autoescape — these are LLM prompts, not HTML. Escaping
turns `&` into `&amp;` in a prompt body, silently, and passes every naive test. The default
happens to be correct for `.prompt.md` names, which is exactly why it must be set explicitly:
a name derived from repo input that ends `.html` would flip it without a line of code changing.

**Would invalidate this:** nothing plausible. If minijinja were abandoned, the AST boundary is
narrow enough to swap, but the autoescape decision would survive the swap unchanged.

---

## D-003 · The SDK renders in the consuming application's process

**Date:** 2026-08-25 · **Status:** accepted · **Touches:** architecture.md §5.1, §5.3

The SDK syncs a bundle at startup and does routing plus rendering in-process. The server's
`POST /v1/prompts/render` remains for Studio, `curl`, CI and languages with no SDK.

**Rejected:** a thin HTTP client SDK, with the server rendering on every call — which is what
the original spec described. Also rejected: shipping the thin client first and migrating later.

**Why:** three things, in ascending order of weight. Latency is the weakest — 5 ms before a
2000 ms model call is noise. Render variables are caller data and potentially PII; on the
server-side path they cross the network on every request, which is an adoption blocker the
moment there is a hosted offering. And decisively: a server-render SDK makes PromptFS a hard
runtime dependency of the customer's production path. "Adding this can take down your app" is
the single largest objection a prompt manager faces.

Migrating later was rejected because the contract and the SDK surface would have to be
designed for the migration anyway, and the intermediate version teaches users a shape we
intend to withdraw.

**Would invalidate this:** a bundle that cannot be bounded in size for real repositories, or a
deployment model where consuming apps cannot hold state at all (edge functions with no warm
start). The universal path already covers the second case.

---

## D-004 · The SDK embeds the compiled Rust core

**Date:** 2026-08-25 · **Status:** accepted · **Touches:** invariant 8, architecture.md §3.3

`promptfs-py` is `promptfs-core` compiled through pyo3 with `abi3`, distributed as ~5 wheels
per release. TypeScript follows in phase 4b via wasm.

**Rejected:** a pure-Python SDK using `jinja2`, with the template language restricted to a
subset both engines agree on and that restriction enforced by the core at parse time.

**Why:** minijinja and Jinja2 are not the same code and diverge at the edges — most sharply on
whitespace handling, which is semantic in a prompt. The pure-Python route is not free: it buys
a *weaker* guarantee and still costs recurring work, in the form of a byte-for-byte conformance
suite maintained forever. Embedding the core costs CI minutes instead, and makes divergence
structurally impossible rather than tested-for.

The payoff shows up somewhere non-obvious: the server can validate every prompt while building
a bundle and *know* the SDK will compile it identically. With two engines that validation
would be advisory.

**Would invalidate this:** a target platform where native wheels are not viable. That would
argue for a restricted-subset fallback for that platform specifically, not for abandoning the
embedded core everywhere.

---

## D-005 · Workspace split lands in phase 1

**Date:** 2026-08-25 · **Status:** accepted · **Touches:** invariant 8

`promptfs-core` and `promptfs-server` are separate crates from the first commit of code.

**Rejected:** the earlier guidance — stay single-crate until something outside the server
binary needs to link the core, i.e. phase 4.

**Why:** that guidance named its own trigger, and D-004 fired it. Doing it now costs ~20 lines
of `Cargo.toml`. Doing it in phase 4 means prising `git2` and `tokio` back out of a core that
has had three phases to grow roots into them — and the dependency boundary is the entire point,
since the core is compiled into strangers' Python processes.

**Would invalidate this:** nothing. The cost is already paid.

---

## D-006 · Whole-environment bundles, not lazy per-prompt fetch

**Date:** 2026-08-25 · **Status:** accepted · **Touches:** architecture.md §5.3

`GET /v1/bundle?env=<env>` returns every active target for that environment in one response.

**Rejected:** fetching each prompt lazily on first use, with push invalidation.

**Why:** a typical environment is under 200 KB. Whole-bundle makes cold start trivially correct,
makes the build-time snapshot a single file, and removes a network stall from the first call to
each prompt. An optional namespace filter covers large repos.

**Would invalidate this:** a real repository whose environment exceeds a few MB of active
targets, or measured memory pressure in a customer process.

---

## D-007 · A broken prompt ships inside the bundle, marked

**Date:** 2026-08-25 · **Status:** accepted · **Touches:** architecture.md §5.3

The server compiles every target while building a bundle. What fails to compile travels as an
`error` object with file and line, and no `source`. The SDK raises only if that specific prompt
is used.

**Rejected:** refusing to serve a bundle that contains any broken prompt.

**Why:** refusing the bundle lets one malformed file in one namespace take down every consumer
of that environment — a blast radius wildly out of proportion to the fault. Marking it keeps
the failure scoped to the caller who actually depends on it, while Studio and the webhook
response surface it immediately to whoever pushed it.

**Would invalidate this:** a deployment model where partial correctness is worse than an
outage. Not this product.

---

## D-008 · The bundle format is additive, with version negotiation as the escape hatch

**Date:** 2026-08-25 · **Status:** accepted · **Touches:** architecture.md §5.3

Within a major version the bundle only gains fields; nothing is removed or repurposed, and
SDKs ignore fields they do not recognise. A `format` integer on request and response exists for
a genuine break: the client asks for the highest it understands, the server serves the highest
both support.

**Rejected:** an unversioned format, on the grounds that we control both ends.

**Why:** we do not control both ends. A wheel published to PyPI cannot be made to upgrade, and
the first time a field changes meaning, every pinned client in the wild misreads it silently.
Additive-only removes ~95% of the problem for free; the integer covers the rest.

**Would invalidate this:** nothing before 1.0. After the first public wheel, this is frozen.

---

## D-009 · The published SLA covers only the hop we own

**Date:** 2026-08-25 · **Status:** accepted · **Touches:** invariant 5

p99 < 2 s from **webhook receipt** to connected SDKs serving the new bundle. The
`git push → webhook delivery` leg is documented as out of scope.

**Rejected:** an end-to-end number measured from `git push`.

**Why:** webhook delivery latency belongs to GitHub, which makes no commitment about it. An
end-to-end SLA would be a promise about someone else's queue, breached by their incident and
not ours.

**Would invalidate this:** a Git provider offering a delivery guarantee we could inherit.

---

## D-010 · An unreachable PromptFS never fails a render

**Date:** 2026-08-25 · **Status:** accepted · **Touches:** architecture.md §5.3

Three layers: a build-time snapshot vendored into the image, live sync over SSE, and a
last-known-good bundle that never expires. The SDK fails only when it has no bundle at all,
and that failure happens when `Client()` is constructed.

**Rejected:** fail-closed by default, and a TTL that expires the cached bundle.

**Why:** this is the mechanism that makes D-003's availability claim real rather than
aspirational. A TTL that expires to empty converts a PromptFS outage into a customer outage on
a delay — the worst possible timing, since it happens after the incident looks resolved.
Failing at construction moves the only real failure to process startup, where a deploy catches
it, instead of to the first render at 3 a.m.

An opt-in `max_staleness=` exists for teams that genuinely prefer fail-closed.

**Would invalidate this:** a regulated use case where serving a stale prompt is worse than
serving nothing. `max_staleness=` already covers it.

---

## D-011 · The routing key defaults to the OpenTelemetry trace id

**Date:** 2026-08-25 · **Status:** accepted · **Touches:** invariant 4

Order: explicit argument → active OTel trace id → contextvar → random UUID with a warning
logged once.

**Rejected:** a fresh random key per call, and requiring the key explicitly on every call.

**Why:** invariant 4's real property is that a *retry* resolves to the same version. A fresh
random key per call breaks exactly that while looking correct — aggregate weights come out
right either way. Requiring it explicitly makes a mandatory parameter forgettable, and its
omission silent. A trace id survives a retry within the same trace by construction, and makes
the trace attributable to a prompt version for free.

**Would invalidate this:** nothing. Where no trace context exists the chain already falls
through, loudly.

---

## D-012 · PromptFS never calls an LLM in production

**Date:** 2026-08-25 · **Status:** accepted · **Touches:** invariant 2

It resolves and renders. The application makes its own provider call. Studio's live-execution
panel sends the user's provider key in a request header, used for that one call and never
written, logged or cached.

**Rejected:** an optional LLM gateway mode, which would capture latency, cost and version
attribution automatically. Rejected separately: calling the provider directly from the browser
via `anthropic-dangerous-direct-browser-access`.

**Why:** a gateway means custodying provider keys in production, against invariant 2, and makes
PromptFS a mandatory hard dependency of every model call — undoing D-003 completely. It is also
a different product, competing with Portkey and Helicone rather than with prompt management.
Browser-direct was rejected because it exposes the key to every script on the page and drags in
per-provider CORS handling.

**Would invalidate this:** nothing short of a deliberate decision to become a gateway product,
which would be a new product and not an addition to this one.

---

## D-013 · No provider-shaped helpers in the SDKs

**Date:** 2026-08-25 · **Status:** accepted

A render result carries `body`, `model`, `temperature`, `resolved_ref`, `commit`,
`bundle_version` and `source`. No `to_anthropic()`, no `to_openai()`.

**Rejected:** thin convenience helpers that assemble a provider request.

**Why:** provider request shapes change on someone else's release schedule, and a helper that
lags is worse than no helper — it works until it silently drops a field. Wiring three values
into a provider call is one line the application already knows how to write.

**Would invalidate this:** a stable cross-provider request standard.

---

## D-014 · Python first, TypeScript via wasm afterwards

**Date:** 2026-08-25 · **Status:** accepted

`promptfs-py` in phase 4; the TypeScript SDK in 4b, with the core compiled to wasm.

**Rejected:** shipping both simultaneously, and shipping TypeScript as a thin HTTP client
alongside an in-process Python SDK.

**Why:** pyo3 and wasm are different release pipelines with different failure modes, and
sequencing them means the second is built with the first's contract already proven. Two SDKs
with *different* execution models was rejected outright — it would put D-003's guarantees in
one language and not the other, which is worse than not shipping the second yet.

**Would invalidate this:** TypeScript demand arriving materially ahead of Python demand.

---

## D-015 · `promptfs pull` is a subcommand, not a fourth crate

**Date:** 2026-08-25 · **Status:** accepted; the binary is renamed `promptfs` by D-044

The build-time snapshot tool lives on the existing `promptfs-server` binary, in HTTP client
mode.

**Rejected:** a separate `promptfs-cli` crate.

**Why:** `pull` only talks to a running PromptFS over HTTP. It needs no `git2` and no server
state, so a fourth crate would exist purely to hold one subcommand, and the binary is already
the distributed artifact.

**Would invalidate this:** the CLI growing commands that need neither the server's dependencies
nor its binary size.

---

## D-016 · gRPC is deferred

**Date:** 2026-08-20 · **Status:** accepted

The original spec said "REST/gRPC". Only REST is planned.

**Why:** the hot path is now in-process (D-003), which removes the per-call latency argument
that motivated gRPC. What remains is the universal path, whose whole point is being reachable
from `curl` and from languages with no SDK — precisely where REST wins.

**Would invalidate this:** a consumer that needs streaming renders, which REST handles badly.

---

## D-017 · `serde_yaml_ng`, not `serde_yaml`

**Date:** 2026-08-25 · **Status:** accepted · **Touches:** the stack table in AGENTS.md

YAML parsing — prompt frontmatter and `.promptfs/deployments.yaml` — uses `serde_yaml_ng`.

**Rejected:** `serde_yaml` 0.9.34, which is what the stack table said until today. Also
rejected: `serde_yml`, a different fork with a history of obfuscated code in its releases.

**Why:** `serde_yaml` was archived by its author in March 2024. There will be no 0.9.35, for
a security report or anything else. This crate parses YAML out of a repository PromptFS does
not control, on a path reachable from an unauthenticated webhook, so "unmaintained" is a
supply-chain position rather than a style preference. `serde_yaml_ng` is API-compatible — the
migration is one line in one manifest — and is maintained. Its transitive
`unsafe-libyaml` is libyaml transpiled to Rust, so the wheel still needs no system library.

**Would invalidate this:** `serde_yaml_ng` going quiet in turn, or the ecosystem converging on
a different maintained fork. The API compatibility that made this switch cheap makes the next
one cheap too.

---

## D-018 · minijinja's `debug` feature is off, by feature and not at runtime

**Date:** 2026-08-25 · **Status:** accepted · **Touches:** invariant 2

`promptfs-core` depends on minijinja with `default-features = false` and the default feature
set minus `debug`.

**Rejected:** keeping the defaults and calling `Environment::set_debug(false)`. Also rejected:
hand-picking a narrower feature list.

**Why:** `debug` is on by default and appends the caller's render variables to the error's
`Debug` output — verified, not assumed:

```
Referenced variables: { secreto: "CARD-4111-1111-1111" }
```

Invariant 2 says render variables never reach an error message. `{:?}` on an error is what
`tracing`, `anyhow` and a panicking `unwrap()` all do, so this leaks through paths nobody
wrote deliberately. A runtime `set_debug(false)` is one deleted line away from being wrong
and nothing in CI would notice; removing the feature makes the leak unrepresentable.

Every other default feature is kept on purpose. Features are public template surface: adding
one later is additive and free, removing one breaks every prompt already written against it,
and a wheel on PyPI cannot be made to upgrade. So the rule is defaults minus what has a
written reason, never a list assembled from scratch.

**Would invalidate this:** minijinja separating error verbosity from variable capture, which
would let us keep the better diagnostics without the leak.

---

## D-019 · No `[workspace.dependencies]` table

**Date:** 2026-08-26 · **Status:** accepted · **Touches:** invariant 8

Each crate declares its own dependencies with its own versions. The root manifest carries
`[workspace.package]` for metadata inheritance and nothing else.

**Rejected:** the idiomatic central `[workspace.dependencies]` table with members writing
`dep = { workspace = true }`. It is what most Rust workspaces do and someone will propose it.

**Why:** it optimises for the wrong thing here. The benefit is keeping one version of a crate
across members — which the shared `Cargo.lock` already does, since the resolver unifies
compatible requirements whether or not the table exists. What the table changes is the *cost
of adding a dependency to `promptfs-core`*: with it, a crate the server pulled in is already
listed at the root and reaching for it in the core is one word, `workspace = true`. Invariant
8 exists because that list ships inside a customer's Python interpreter, and
`check-invariants.sh` only catches the seven names it knows. Making the core spell out every
version keeps each addition a deliberate act with a diff worth reading.

**Would invalidate this:** the two crates converging on a large shared dependency set, where
the drift risk from duplicated version requirements outweighs the friction. A third crate
(`promptfs-py`) that legitimately shares the core's exact list would be the trigger to
re-examine.

---

## D-020 · The frontmatter split is positional, and the first close wins

**Date:** 2026-08-27 · **Status:** accepted · **Touches:** invariant 6, managed-repo contract

`split_frontmatter` recognises delimiters by position, never by content. The block exists only
if line 1 is `---` followed by nothing but spaces or tabs; it ends at the *first* subsequent line
of that same shape. Leading whitespace never opens or closes: `  ---` is content.
After that line the function stops looking, so `---` inside the body is ordinary text. `\r\n`
is a delimiter line ending too, a delimiter at EOF with no trailing newline closes the block,
and the resulting empty body is not a format error.

**Rejected:** taking the *last* delimiter (`rfind`), which protects a `---` written inside the
frontmatter's own YAML. Also rejected: feeding the bytes to an incremental YAML parser and
splitting where it reports the document ended, which is the only way to be actually correct.

**Why:** the two halves are not symmetric. The body is caller text bound for a model — prose,
Markdown, anything, `---` horizontal rules included — while the frontmatter is a small YAML
whose schema we own and whose authors we can tell to avoid one construct. Last-wins trades a
common case for a rare one. The cost of first-wins is smaller than it looks: a delimiter only
counts at column 0, and a YAML block scalar's content is indented, so the obvious hole — a
`---` line inside a `description: |` — cannot occur, and a test pins that. What remains is a
column-0 `---` in the frontmatter, which is a YAML *document separator*: the file was not
single-document frontmatter to begin with. Jekyll, Hugo and Astro share the same rule, and it
fails loudly, because `serde_yaml_ng` then receives truncated prose and rejects it. The
incremental parser is correct and unaffordable: it would parse YAML before the caller has
decided to, and hand back owned values instead of the two borrowed slices invariant 6 wants.

**Also rejected:** requiring the line to be exactly `---`, with no trailing blanks. Six of the
seven implementations surveyed — Zola, Cobalt, pulldown-cmark, gray_matter, Jekyll, Astro —
accept them, and a trailing space is invisible in an editor: the author sees a correct file and
an error naming line 1. What is *not* copied is gray-matter's and Astro's tolerance of arbitrary
trailing text, or a `trim()` on the whole line, which would let an indented `---` close the block
from inside a YAML block scalar.

**Would invalidate this:** a contract change that gives a column-0 `---` meaning inside the
frontmatter — multi-document frontmatter, or a dialect where the separator is content. The fix
then is an escape the contract defines, not last-wins, which would only move the failure into
the body.

---

## D-021 · Prompt frontmatter tolerates unknown fields

**Date:** 2026-08-27 · **Status:** accepted · **Touches:** consumer contract

`PromptMeta` accepts fields it does not know instead of rejecting them.

**Rejected:** `#[serde(deny_unknown_fields)]`, which would catch a typo — `temprature: 0.1` —
at parse time instead of letting it be silently ignored.

**Why:** the reader is whichever wheel the customer happens to have installed, and a wheel
already on PyPI cannot be made to upgrade. Any field added in a later version is "unknown" to
every older reader, so rejecting unknown fields turns a forward-compatible file into a hard
failure at render time, and makes the bundle format's additive rule unenforceable in practice.
Catching typos belongs to `contract-check`, which can warn without failing a production render.

**Would invalidate this:** a field whose *absence* changes behaviour silently — a `disabled:
true` that an old reader ignores while the author believes the prompt is off. That calls for a
version marker in the file, not for rejecting unknown fields.

---

## D-022 · `deployments.yaml` is read at one control ref, and environments come from it

**Date:** 2026-09-26 · **Status:** accepted · **Touches:** managed-repo contract, architecture.md §4, §5.3

The server reads `.promptfs/deployments.yaml` at a single configured ref, the *control ref*:
`heads/main` unless set otherwise. Each target's prompt source is read at the target's own ref.
The environments that exist are the ones the file names, and a request for any other is a 404.
The bundle's `from_commit` is the control ref's commit. What describes the server's own
deployment — repository URL, credentials, listen address — comes from environment variables,
never from the repository.

**Rejected:** a control ref per environment (`heads/production` governing production),
environments declared in the server's configuration, and following the remote's default branch
automatically.

**Why:** one ref gives one answer to "what does production serve", and turns every routing
change — a canary weight, a promotion, a rollback — into an ordinary reviewed commit. A list of
environments in the server's configuration would be a second list to drift from the file. A 404
for an unknown environment makes `env="prodution"` fail when the SDK client is constructed, at
deploy time (D-010), instead of producing a client that serves nothing. Following the remote's
default branch was rejected because a rename would silently move what production obeys, where an
explicit ref that does not exist fails at startup.

**Would invalidate this:** teams that need a different review or protection policy for production
routing than for staging. Per-environment control refs would then earn their complexity.

---

## D-023 · A prompt with no entry for an environment is not served there

**Date:** 2026-09-26 · **Status:** accepted · **Touches:** managed-repo contract, architecture.md §4

If `deployments.yaml` has no entry for a prompt in an environment, the prompt does not exist in
that environment. Resolving it is an error naming the prompt and the environment — a 404 on the
server path — never a fallback.

**Rejected:** falling back to the control ref's head. Also rejected, for now: an
environment-level default ref (`staging: default: heads/main`).

**Why:** deploying has to be an explicit act. With a fallback, a prompt merged to `main` and never
reviewed for production reaches production because nobody wrote a line saying it should not. An
environment-level default is a fair convenience, but it widens the public contract; it is
additive, so it can arrive later without breaking a single repository, while a fallback cannot be
withdrawn once people rely on it.

**Would invalidate this:** one line per prompt per environment proving to be real friction. The
answer then is the environment-level default, added additively — not an implicit fallback.

---

## D-024 · One instance serves one repository

**Date:** 2026-09-26 · **Status:** accepted · **Touches:** architecture.md §2.1

A PromptFS server instance serves exactly one repository. §2.1's "multi-repository support" —
separating projects or business domains — means one instance per repository.

**Rejected:** one instance serving a configured list of repositories.

**Why:** prompts are addressed as `<namespace>/<name>`, and two repositories can both define
`support/classifier`. Serving both from one instance forces the repository into the prompt's
name, which changes the public contract for every user, single-repository users included. One
instance per repository keeps configuration, credentials, webhooks and failures apart: a revoked
token or a broken `deployments.yaml` in one domain cannot touch another. An instance idles under
50 MB, so the separation is cheap.

**Would invalidate this:** prompts that need to include templates from another repository, or
enough repositories that one process each becomes the operational burden.

---

## D-025 · A webhook is a hint: verified when a secret is set, absent when not

**Date:** 2026-09-26 · **Status:** accepted · **Touches:** invariant 5, architecture.md §5.3

The server takes a webhook only as a signal that the repository changed. It does not read the
payload to learn what changed: it fetches, then compares its refs before and after. Concurrent
deliveries coalesce into a single fetch. The webhook route exists only when a secret is
configured, and every delivery is verified against it — GitHub's `X-Hub-Signature-256`
(HMAC-SHA256 with a `sha256=` prefix, compared in constant time); GitLab's `X-Gitlab-Token`, or
`webhook-signature` in its newer signing mode. Without a secret the server runs on polling alone.

**Rejected:** trusting the payload's account of what changed, and accepting unsigned deliveries.

**Why:** invariant 1 already makes a webhook harmless as a source of content — the server always
reads the truth from Git — so a forged delivery costs at most one fetch, and coalescing caps even
that. Trusting the payload would reintroduce a second, forgeable account of what changed. Tying
the route to the secret makes a misconfiguration degrade freshness instead of opening an
endpoint: forgetting the secret is slow, not unsafe.

**Would invalidate this:** a Git provider that cannot authenticate its deliveries at all. It gets
polling, which is already the fallback.

---

## D-026 · Machine clients use environment-scoped tokens; no authentication means loopback only

**Date:** 2026-09-26 · **Status:** accepted · **Touches:** invariant 2, consumer contract, architecture.md §5.2, §5.3

`GET /v1/bundle` and `POST /v1/prompts/render` require a bearer token. Tokens come from
environment variables, are read-only, and each is scoped to the environments it may read. A
server with no authentication configured — no tokens and no Studio sign-in — listens on the
loopback interface only.

**Rejected:** tokens as an opt-in, with an open server by default. Also rejected: delegating
authentication entirely to the network — a private subnet, a service mesh — with no check in
PromptFS.

**Why:** a bundle is the source of every prompt deployed in an environment, and prompts are often
the customer's intellectual property; an open default leaks all of it on the first misconfigured
deploy. Tokens are configuration, not data, so they need no store (D-001), and they give least
privilege: an application holds a token that reads its own environment and nothing else — never
a Git credential. Binding to loopback when nothing is configured makes "listening publicly without
authentication" unrepresentable rather than discouraged, and lets phase 1 ship its render
endpoint before tokens exist.

**Would invalidate this:** deployments where handing a secret to every application is harder than
securing the network. A network-delegation mode would then be added — explicit, and logged loudly
at startup.

---

## D-027 · Studio identity belongs to the Git provider; saving is a pull request

**Date:** 2026-09-26 · **Status:** accepted · **Touches:** D-001, architecture.md §2.1, §5.4

People sign in to Studio with their Git provider's OAuth, and may see or change what the provider
lets them see or change in the repository. Saving is proposing: Studio creates a branch, a commit
and a pull request through the provider's API, with the signed-in user's own token. The session
travels in a signed, encrypted cookie whose key comes from an environment variable; the server
stores nothing. One adapter per provider, GitHub first.

**Rejected:** a PromptFS user and role store. Also rejected: an SSO proxy in front of Studio
passing identity in a header, with commits pushed by `git2` under a server credential; and a
read-only Studio in v1.

**Why:** a user and role store is a database, which D-001 rules out — and the provider already
has users, teams and per-repository permissions. Delegating means the provider enforces who may
write, branch protection applies unchanged, and the Git history names the person behind each
change. A server credential would make every change the same bot's, and lose that audit trail.
The provider's API is needed regardless: a pull request is a provider concept, not a Git one. A
read-only Studio was rejected because editing and proposing is most of the reason Studio exists.

**Would invalidate this:** a provider with no API, such as a bare Git server. It would fall back
to a `git2` push to a branch, with the pull request opened by hand.

---

## D-028 · One active server instance per repository

**Date:** 2026-09-26 · **Status:** accepted · **Touches:** invariants 4 and 5, D-009, architecture.md §2.2

v1 runs a single active instance per repository, restarted by its orchestrator when it fails.
Replicas behind a load balancer are not supported. This narrows D-009: its SLA is exact because
the only instance is the one that receives the webhook.

**Rejected:** several replicas with eventual consistency.

**Why:** without a shared database each replica keeps its own clone, and the replicas that did
not receive the webhook lag until their next poll. In that window a universal-path retry can land
on a lagging replica and resolve a different version — the exact failure invariant 4 exists to
prevent — and an SDK that reconnects to one swaps back to an older bundle. The single instance
costs little: D-010 makes an outage invisible to every application with an SDK, and the load
that grows with usage — rendering — runs inside those applications, so the server's load grows
with the number of application instances rather than with their traffic. For comparison
(checked 2026-09-26), Langfuse replicates freely because every replica reads the same Postgres;
it pays with a database to operate, a 60-second SDK cache by default, and A/B splits drawn at
random on every call.

**Would invalidate this:** universal-path traffic in production that needs high availability
before the TypeScript SDK exists, a fleet large enough to exceed one instance's SSE capacity, or a
hard availability requirement on Studio. Replicas then need routing-key affinity at the load
balancer and an SDK that refuses to swap to an older bundle — and since a published wheel cannot
be upgraded (D-008), that refusal has to ship in the first wheel if replicas are ever to be an
option.

---

## D-029 · A missing input always fails the render, and names the input

**Date:** 2026-10-03 · **Status:** accepted · **Touches:** invariants 2 and 6, consumer contract

Two layers, both in `CompiledPrompt::render`. First, every name declared in `inputs:` must be
present in the caller's variables; the first one absent, in declaration order, fails the render
with `InputNotFound { prompt_path, input_name }` before the engine runs. Second, the engine runs
with `UndefinedBehavior::Strict`, so a variable the template uses but the author never declared
— the typo case — fails with `RenderFailed`. A supplied null is a value, not an absence: it
passes the check and renders as `None`. Authors write an optional variable as
`{% if x is defined %}` or `{{ x | default("…") }}` — both pass under strict mode.

**Rejected:** `Lenient`, minijinja's default — a typo'd or forgotten variable renders as empty,
the request succeeds, and a mutilated prompt reaches the model with nobody told. Rejected too:
`Strict` alone — its error says `undefined value` and names nothing, so the caller cannot tell
which input to supply. And reporting every missing input at once — it makes the variant a
`Vec`, a heavier public contract for an error the caller fixes one deploy at a time.

**Why:** an error that names the missing input and the file turns a silent quality regression
into a failure the caller can act on, and invariant 2 holds by construction: the variant has a
name field and no value field. The check costs no extra conversion on the hot path — the
variables become a `minijinja::Value` once and the engine renders that same value — and it
allocates only on failure.

**Would invalidate this:** prompts in the wild that rely on silently empty optional variables
at a scale where `is defined` is an unreasonable migration, or a need for optional declared
inputs — which would become a frontmatter field (`optional: true`), additive under D-021, not a
return to `Lenient`.

---

## D-030 · Routing hashes the prompt address and the key with FNV-1a, 64-bit

**Date:** 2026-10-03 · **Status:** accepted; the reduction modulo `total_weight` is superseded by D-032 · **Touches:** invariant 4, consumer contract

A deployment picks its target from `fnv1a_64(address ‖ 0x00 ‖ routing_key) % total_weight`,
where `address` is `<namespace>/<name>`. Targets own consecutive slices of `0..total_weight` in
declaration order, each as wide as its weight; a weight of zero owns no slice. The hash, its
constants and that byte layout are pinned by tests against values computed outside Rust.

**Rejected:** `std`'s `DefaultHasher` — its documentation says the algorithm is unspecified and
must not be relied on across releases, so a toolchain upgrade could re-route every key while
the server and a wheel built months apart disagree. xxHash — a better distribution, at the cost
of a new dependency in the core, which ships inside customers' processes. SHA-256 — a
cryptographic hash defends against an adversary choosing keys, which no one here is. Hashing
the key alone — every prompt then maps a trace to the same point, so the traces in one 10%
canary are exactly the traces in every other 10% canary, and when quality drops nobody can
tell which canary did it.

**Why:** the promise is "the same key resolves to the same ref" across processes, languages
and years, so the algorithm must be published and frozen. FNV-1a is a few lines, has no
dependency, and its distribution measured 9.98% on a 90/10 split over 10,000 sequential keys.
Hashing the address in makes two prompts' canaries share ~1% of traces instead of all of them,
and costs nothing: the bytes are streamed into the hash, never concatenated.

Consequence worth knowing: reordering a deployment's targets moves the slices, and so re-routes
keys, even when the weights are unchanged.

**Would invalidate this:** a measured distribution problem on real routing keys — which would
mean a new hash behind a new bundle format version, never a silent swap.

---

## D-031 · `deployments.yaml` loads whole or not at all, and refuses what it cannot read

**Date:** 2026-12-06 · **Status:** proposed · **Touches:** managed-repo contract, invariant 4, D-021, D-023

`Deployments::parse` turns the file into one `Ruleset` per environment, keyed by prompt address.
Any defect fails the whole file: invalid YAML, a missing `targets` or `weight`, a bare ref, an
environment with no weight, an unknown `strategy`, or a key declared twice at any level. Unknown
*fields* are still tolerated, as in prompt frontmatter (D-021). `strategy` is optional and accepts
`weighted` and `canary`, which name the same algorithm.

**Rejected:** loading the valid entries and dropping the broken ones, as the bundle does for a
prompt that fails to compile. Reading an unknown `strategy` as `weighted`. Accepting a repeated
key, which is what `serde_yaml_ng` does by default — the last one silently wins.

**Why:** the bundle isolates one broken *prompt* because the rest are independent; a routing table
is not. Dropping one entry turns a typo in a canary line into that prompt being unserved in
production (D-023), while rejecting the file leaves the last good ruleset serving and puts the
error in the webhook response and Studio. An unknown strategy is D-021's own exception: a field
whose meaning an old reader would silently get wrong. A repeated `production:` is the same failure
with no version skew at all — the author sees two entries and the router obeys one.

**Would invalidate this:** repositories large enough that one team's typo blocking another team's
rollout is real friction. The answer then is per-namespace files, not partial loading.

---

## D-032 · Routing reduces the hash to a fixed space of 10,000 buckets

**Date:** 2026-12-07 · **Status:** accepted · **Touches:** invariant 4, consumer contract, D-030

A key's bucket is `fnv1a_64(address ‖ 0x00 ‖ routing_key) % 10_000`. The weights only decide who
owns each bucket: targets own consecutive slices of `0..10_000` in declaration order, each ending
at `cumulative_weight * 10_000 / total_weight`, rounded down. A target with a positive weight too
small to own one bucket fails the deployment (`BelowResolution`) instead of being silently never
picked. The hash and its byte layout are unchanged from D-030.

**Rejected:** D-030's reduction modulo `total_weight`. Also rejected: a larger space such as
`2^32`, and keeping the modulo while requiring weights to sum to 100.

**Why:** with the modulo, the point a key lands on depends on the total weight. An author who
ramps a canary by rewriting `9:1` as `4:1` changes the total from 10 to 5, and almost every key
moves — including keys that were already in the canary and now go back to stable. That is
exactly what a canary ramp or a per-customer A/B cannot tolerate: a user who saw the new version
sees the old one again, and an experiment's groups are reshuffled halfway through. With a fixed
space a key's bucket never changes, so widening the canary's slice only moves keys into it.
`ramping_a_canary_up_never_moves_a_key_back_to_stable` pins that property across rewritten
totals. Requiring weights to sum to 100 would fix it too, but turns "weights need not sum to 100"
into a breaking contract change and a parse error for files that are valid today. 10,000 buckets
gives 0.01% resolution, which is finer than anyone splits traffic, and keeps the bucket readable
as a percentage with two decimals; a larger space buys resolution nobody uses.

Consequence: every key re-routes once when this ships, since its point is now taken modulo a
different number. No wheel has been published yet, so nothing in the wild depends on D-030's
points. After the first wheel this is frozen with the hash (D-008).

**Would invalidate this:** a real need to split traffic below 0.01%, which would mean a new space
behind a new bundle format version.

---

## D-033 · Inputs may be typed, optional or defaulted; model settings pass through as `config`

**Date:** 2026-12-07 · **Status:** accepted · **Touches:** managed-repo contract, invariants 2 and 6, D-021, D-029

`inputs:` keeps its list form — a bare name is a required input of any type — and also accepts a
map of name to `type`, `description`, `optional` and `default`, read in file order. `type` is one
of `string`, `number`, `integer`, `boolean`, `array`, `object`; an unknown one fails the file, and
so does an input declared twice. At render, in declaration order: a supplied value of the wrong
type fails with `InputWrongType` naming the input and the declared type; an absent input takes its
default, is skipped when optional, and otherwise fails with `InputNotFound` as before. A null is of
no type. `config:` is a map passed through as written and never read by PromptFS.

**Rejected:** inferring inputs from the template — it cannot tell a required input from one the
template guards with `is defined`, and it names no type. Full JSON Schema for inputs, as dotprompt's
Picoschema or Prompty's property lists approach it — a much larger public surface to freeze in the
first wheel, when six kinds cover what a prompt's variables are. Named model fields (`max_tokens`,
`top_p`, `stop`) in `PromptMeta` — each one is a release of ours chasing a provider's API, which
D-013 already refuses for request shapes.

**Why:** D-029 left optional inputs as "an additive frontmatter field" for the day they were
needed; agents and chat prompts need them now, along with defaults and types, and all three are
additive under D-021 — every file valid before is valid and means the same. A type check turns "the
caller passed a dict where the prompt expected a string" from a garbled prompt into an error that
names the input, and it costs a kind comparison per declared input. The error carries the declared
type and never the value's, because the value's type is still a fact about caller data
(invariant 2). Defaults are converted to engine values once at compile time, so applying one on the
render path is a merge, not a YAML conversion (invariant 6). An unknown `type` fails the file for
the reason D-031 fails an unknown `strategy`: an older reader ignoring it would accept values the
author meant to refuse.

**Would invalidate this:** prompts needing nested shapes validated (an object with required keys).
That is a `schema:` field beside `type`, additive, not a reason to replace `type`.

---

## D-034 · Bundles are ordered by the control ref's commit time, and an SDK never swaps backwards

**Date:** 2026-12-07 · **Status:** accepted · **Touches:** consumer contract, invariants 1 and 4, D-008, D-028

The bundle carries `from_commit_time`, the committer time of the control ref's commit in Unix
seconds. An SDK swaps to a new bundle only when `(from_commit_time, from_commit)` is greater than
the bundle it serves; otherwise it keeps serving what it has. A rollback is published as a new
commit (`git revert`), which is newer by construction. A force-push of the control ref to an older
commit is not a supported way to roll back: SDKs keep the newer bundle until a newer commit lands.

**Rejected:** a sequence number assigned by the server — it is state outside Git, lost on restart and
different per instance (D-001, invariant 1). The bundle's content hash — it identifies a version but
cannot order two. Git ancestry — the SDK has no repository to ask, and a bundle cannot carry the
history. Shipping no ordering in the first wheel and adding it later.

**Why:** D-028 states the condition for ever running replicas: an SDK that refuses to swap to an
older bundle, and since a published wheel cannot be upgraded (D-008), that refusal must ship in the
first one. The same rule already protects a single instance: an SSE reconnect racing a fetch, or a
build-time snapshot older than the live bundle, must not move an application back in time. The
committer time is in the commit itself, so every instance and every `promptfs bundle` run computes
the same value from Git alone. The SHA breaks ties between commits made in the same second. Clock
skew between committers can misorder two commits seconds apart; the only consequence is that the
later of them waits for the next commit, and a commit made from a skewed clock is the author's to fix.

**Would invalidate this:** teams that roll back by force-pushing the control ref and cannot change
that habit. The fix then is an explicit `rollback_of:` marker in the bundle, additive, not dropping
the rule.

---

## D-035 · Chat roles are template functions, and caller data is stripped of their markers

**Date:** 2026-12-07 · **Status:** accepted · **Touches:** prompt format, invariants 2, 3 and 6

A body calls `{{ role("system") }}`, `{{ role("user") }}` or `{{ role("assistant") }}` to start a
message, and `{{ history(turns) }}` to insert earlier turns, each `{role, content}`. The functions
print a marker delimited by NUL bytes; after rendering, `render_messages` splits on the markers and
`render` removes them. Text before the first role belongs to the user, so a prompt with no roles is
one user message and every existing prompt renders as it did. A body that never contains the words
`role` or `history` cannot call either function, so for it rendering skips all of this.

When the body can call them, every NUL in the caller's variables is replaced by U+FFFD before the
render, so no value the caller supplies can contain a marker: a user message can never promote
itself to `system`. `history()` replaces NULs in the content it is given for the same reason. Errors
from both functions name the accepted roles and never the value received (invariant 2).

**Rejected:** a file per role (`system.md`, `user.md`) — one prompt becomes several files with one
history, and a role cannot depend on an input. A `{% role %}…{% endrole %}` block tag — minijinja
has no custom tags; it means forking the engine. Separator lines in the text (`### system`) — any
caller value containing the separator forges a role, and escaping it changes what the model reads.
Sanitizing on output in a formatter — macro output is a plain string when autoescape is off
(invariant 3), so a role written inside a macro would be stripped as if the caller had sent it.
Dotprompt's `{{role "system"}}` syntax as is — it is Handlebars, not Jinja; the function keeps its
name and meaning.

**Why:** every chat API, and MCP's prompts, take a list of messages, and a system prompt is where
most of a prompt's instructions live. Without roles the SDK can only send one user message, and
each caller rebuilds the list by hand around the rendered text, which is the drift the core exists
to prevent. Functions keep the body plain Jinja: a role can sit in an `if`, a loop or a macro. The
NUL byte is the one character a prompt has no use for, so replacing it in caller data changes
nothing a model would read, and it costs one scan of the variables, only for prompts that use roles.

**Would invalidate this:** providers needing message parts beyond text (images, tool calls) in the
template. That is a richer `history()` entry and a `Message` with parts, additive; the marker scheme
stays.

---

## D-036 · `check` and `render` are offline subcommands of the server binary

**Date:** 2026-12-07 · **Status:** accepted · **Touches:** D-015, the binary's surface

`promptfs-server check [DIR]` compiles every `prompts/**/*.prompt.md` in a working tree and parses
`.promptfs/deployments.yaml` if present, printing each failure with its file and line and exiting 1.
`promptfs-server render FILE [--vars-file PATH|-] [--messages]` renders one file and prints the body,
or the chat messages as JSON. Both read the disk and hand the bytes to the core; neither touches Git
or a server.

Variables come only from a file or stdin, never from an argument: an argument lands in shell history
and in `ps`, and render variables are caller data (invariant 2). Errors print the core's `Display`,
which names the input and never its value.

`check` does not verify that deployed refs contain the prompts they route to: those refs are not on
disk. That belongs to the bundle build, which reads Git (task 7).

**Rejected:** a separate `promptfs-cli` crate — D-015's argument holds: the binary is the artifact
we ship, and these commands are a few hundred lines of std. `clap` — two subcommands and three flags
do not pay for a dependency; it is the obvious move once `pull`, `bundle` and `serve` arrive.
Variables as an inline `--vars '{...}'` argument, the usual CLI convenience, for the reason above.

**Why:** an author needs to know a prompt compiles before pushing it, and CI needs the same answer
on every pull request, before any server exists. Rendering locally through the core is also the
cheapest way to see exactly what an SDK will send — the same code, by invariant 8.

**Would invalidate this:** the binary's size or system dependencies (`libgit2`) becoming a cost for
people who only want `check` in CI. Then the offline commands move to a small crate of their own,
which is D-015's own invalidation condition.

---

## D-037 · The core builds the bundle from a read closure, and versions it with FNV-1a

**Date:** 2026-12-07 · **Status:** accepted · **Touches:** consumer contract, invariants 6 and 8, D-006, D-007

`build_bundle(ruleset, control_commit, read)` lives in `promptfs-core`. `read(git_ref, path)` is the
caller's Git layer: it resolves the ref and returns the commit, the blob id and the file's text, or
a one-line reason. The core compiles every target and writes a failure as the prompt's `error`, with
file and line, so a bundle never carries a source that does not compile (D-007). `LoadedBundle` is
the reverse: every target compiled once, every deployment's buckets computed once, and `resolve`
borrowing everything so a render allocates nothing beyond its output (invariant 6).

Each target carries `blob`, the Git object id of the prompt file. The bundle's `version` is
`fnv1a64:<hex>` over every field, NUL-separated.

**Rejected:** building the bundle in the server — `promptfs bundle` would need a second copy, and two
builders drift (invariant 8 applied to the bundle). Passing pre-read sources in a map — the caller
would have to know which refs and paths a ruleset needs, which is the core's knowledge. A SHA-256
version — it adds a hashing crate to every customer process for an ETag; nothing trusts the value,
it only has to change when the content does, and FNV-1a already ships here for routing. Deriving the
version from `from_commit` alone — a moved target ref changes the content without changing the
control commit.

**Why:** the CLI (serverless mode) and the server must produce byte-identical bundles from the same
Git state, and an SDK must load either. The blob id is free when reading Git and is the only stable
identity of a prompt's *content*: two refs with the same file share it, which lets telemetry compare
prompts instead of commits (D-038).

**Would invalidate this:** a bundle that must be verified by a party that does not trust the server.
That is a signature field, additive; the ETag stays.

---

## D-038 · Telemetry attribute names are `promptfs.*` and part of the contract

**Date:** 2026-12-07 · **Status:** accepted · **Touches:** invariants 2 and 4, consumer contract

`promptfs_core::telemetry` names the attributes an SDK puts on the caller's current span:
`promptfs.prompt`, `promptfs.environment`, `promptfs.ref`, `promptfs.commit`, `promptfs.source_oid`,
`promptfs.bundle`, and `promptfs.experiment` once experiments exist. `Resolved::attributes()` returns
them with borrowed values. Render variables, rendered text and the routing key never have an
attribute (invariant 2).

**Rejected:** OpenTelemetry GenAI names — the conventions are still in development and define no
prompt-version attribute; we will also emit theirs if they add one. Langfuse's
`langfuse.observation.prompt.*` as the primary names — vendor-specific, and its version is an integer
we do not have; an adapter can write them. Leaving names to each SDK — two SDKs would spell them
differently and no dashboard would work across them.

**Why:** invariant 4 says a render must be attributable to a prompt version; attributes on the span
the caller's own instrumentation creates are how that reaches every backend without PromptFS storing
anything (D-001) or proxying model calls (D-012). Once a customer builds an alert on
`promptfs.commit`, the name cannot change, so it is fixed before the first wheel (D-008).

**Would invalidate this:** OpenTelemetry standardising prompt attributes. Then both are emitted for a
major version and ours are deprecated, never silently dropped.

---

## D-039 · The Python SDK is a thin pyo3 module plus plain Python

**Date:** 2026-12-07 · **Status:** accepted · **Touches:** D-004, D-010, D-011, D-038, invariants 2, 4 and 8

`crates/promptfs-py` builds `promptfs._core`: a `Bundle` that parses bundle JSON, loads it through
`LoadedBundle` and renders with the GIL released. Everything else is Python in `sdks/python`: the
`Client` (reads the bundle once at construction, swaps a newer one in with `load`/`reload`, never an
older one), the routing key (explicit, then the OpenTelemetry trace id, then a context variable, then
a random key with one warning), and telemetry. Variables cross into Rust as JSON.

Telemetry uses the OpenTelemetry *API* only, imported if present, and never configures an exporter.
With a recording span it sets the `promptfs.*` attributes (D-038), adds a `promptfs.exposure` event,
and `Client.feedback` adds a GenAI `gen_ai.evaluation.result` event. `PROMPTFS_TELEMETRY=off` and
`PROMPTFS_EXPOSURE_EVENTS=off` switch them off; `span_attributes=` and `on_render` extend them.
Telemetry and listeners swallow their own errors: neither can fail a render.

The wheel targets abi3 from CPython 3.10: the oldest version the CI runners still install, so the
oldest we can test. A floor we do not test is a promise we cannot keep.

**Rejected:** the client in Rust — the routing key and telemetry need the interpreter's own
`contextvars` and `opentelemetry`, which Rust would reach only through Python calls anyway. A hard
dependency on `opentelemetry-api` — the SDK must install into applications that do not use it.
Converting dicts to Rust values directly (`pythonize`) — a dependency to save microseconds nobody has
measured; marked `ponytail:` where the JSON crossing happens.

**Why:** the boundary keeps invariant 8 structural — Python never renders — while the parts that are
about Python stay idiomatic and testable with pytest. Telemetry on by default with nothing to
configure is what makes invariant 4's attribution reach the customer's backend in practice.

**Would invalidate this:** a profile showing the JSON crossing matters next to a model call. Then the
module takes a dict; the Python API does not change.

---

## D-040 · Living beside the Open Knowledge Format: shared conventions now, `knowledge()` later

**Date:** 2026-12-07 · **Status:** accepted · **Touches:** managed-repo contract, D-021, D-008

OKF (Open Knowledge Format, v0.3) describes knowledge for agents as Markdown files with YAML
frontmatter, the same shape as a prompt file. Three parts, each in the version where it belongs:

1. **Shared conventions — v0.1, before the first wheel.**
   - `superseded_by: <namespace>/<name>` in a prompt's frontmatter marks it as replaced, with OKF's
     meaning. It is informational: routing still follows `deployments.yaml`. `check` fails when the
     successor has no prompt file and warns while a superseded prompt is still deployed.
   - Keys of the form `x-<producer>-<name>` are reserved for producers. PromptFS never defines one,
     already accepts them (D-021), and any tool of ours that rewrites a frontmatter — Studio — keeps
     them as written.
2. **Coexistence — v0.1, no code.** A prompt file has no `type` key, so an OKF consumer reading the same
   repository skips it, and PromptFS reads only `*.prompt.md` under `prompts/`, so OKF files never
   reach the compiler. Prompt files must not gain a `type` key: it would make OKF consumers ingest
   templates as knowledge.
3. **`{{ knowledge("path/concept") }}` — v0.4.** A template function that inserts an OKF concept's body,
   read from the same commit as the prompt and shipped in the bundle, optionally restricted to a trust
   tier (`human-reviewed`). Additive to the bundle format, so it does not need to exist before the first
   wheel.

**Rejected:** declaring prompts as an OKF type now — OKF is pre-1.0 and its minor versions may still
break, and our contract freezes at the first wheel (D-008). Shipping `knowledge()` in v0.1 — it adds a
second kind of file to the bundle before the first one is stable, and nothing in the contract has to
change to add it later. Our own deprecation key (`deprecated: true`) — a second spelling of what OKF
already names.

**Why:** prompts and knowledge will live in the same repositories, and agent tooling increasingly reads
OKF. Sharing its two cheap conventions now costs nothing and avoids a rename later; the integration
that injects knowledge into prompts is where the value is, and it is additive.

**Would invalidate this:** OKF changing the meaning of `superseded_by` or the `x-` rule before 1.0. Then
ours keeps its meaning, documented as diverging.

---

## D-041 · `eval` runs promptfoo-shaped cases offline; a model is reached only through the author's command under `--live`

**Date:** 2026-12-07 · **Status:** accepted · **Touches:** D-012, D-036, invariants 2 and 8, the
managed-repo contract (`<name>.eval.yaml`)

`promptfs-server eval [DIR|FILE]` runs every `prompts/**/<name>.eval.yaml` against the sibling
`<name>.prompt.md` and exits 1 if any case fails or errors, or any eval file is invalid. It writes
JUnit XML (`--junit PATH`) and a CTRF JSON report (`--json PATH`, `-` for stdout) next to a human
summary.

**The file.** The test-case shape is promptfoo's, by name and meaning: `tests[]` of `description`,
`vars`, `assert[]` and `threshold`, a file-level `defaultTest` whose `vars` sit under each case's
and whose assertions run first. Assertions are promptfoo's deterministic ones — `equals`,
`contains`, `icontains`, `contains-any`, `contains-all`, `icontains-any`, `icontains-all`,
`starts-with`, `regex`, `is-json` and `contains-json` (both with an optional JSON Schema, inline or
`file://`), each with the `not-` prefix — plus `llm-rubric`, with `weight`, `metric` and, for the
rubric, `threshold`. A case copied out of a `promptfooconfig.yaml` runs here unchanged, and back.
The prompt is implicit: it is the file next door.

**Offline by default.** The default provider is promptfoo's `echo`: the output under test is the
rendered prompt, produced by the core exactly as an SDK produces it (invariant 8). That is what a
pull request most often breaks — an input renamed, an instruction dropped, a `role()` lost — and it
needs no network, no key and no model. A file may set `provider: { command: [argv...] }`, at file
or case level, and `grader: { command: [...] }` for `llm-rubric`. Those cases and assertions run
only with `--live`; without it they are reported as skipped, never checked against the render.

**A provider is the author's program.** It reads one JSON request on stdin — `prompt`,
`messages`, `model`, `temperature`, `config`, `prompt_name`, `purpose` — and prints the answer on
stdout. The grader gets the same shape (a rubric prompt modelled on promptfoo's default) and prints
promptfoo's grade, `{"pass", "score", "reason"}`. The command is an argv list, never a shell
string; the request goes on stdin, not in an argument, because arguments show in `ps` (D-036).
PromptFS links no HTTP client and holds no provider key (D-012): the script reads its key from its
own environment.

**Privacy.** Reports never quote the output under test, because it carries the case's variables:
failure reasons name the check and its expected value, which come from the eval file, and a schema
failure names the JSON pointer and keyword, not the validator's message, which quotes the value.
`--show-output` is the explicit opt-in that puts the output in all three reports. The provider's
stderr is inherited, unread.

**Strictness.** Unknown keys in a case or an assertion fail the file, with its path and the case
and assertion number. promptfoo's `transform`, `rubricPrompt` or `javascript` change *what* is
checked, and a runner that ignored them would report a pass for a check that never ran.

**Rejected:**
- *Running promptfoo itself.* A Node dependency in every CI, a second template engine (Nunjucks)
  rendering a Jinja prompt — a second render implementation, which invariant 8 forbids.
- *OpenAI Evals' format.* The open-source registry is Python classes keyed by YAML, and the hosted
  Evals API's `testing_criteria` (`string_check`, `label_model`, `score_model`) are bound to OpenAI's
  service. promptfoo's YAML is the provider-neutral shape authors already write. A JSONL importer is
  cheap later if anyone asks.
- *Built-in HTTP providers for OpenAI or Anthropic.* An HTTP client and TLS stack in the binary, and
  key handling in our code, for what a ten-line script does with the vendor's own SDK. The first
  candidate if the command protocol proves a burden: an OpenAI-compatible provider, which most
  vendors and local servers also speak.
- *Assertions checked against the render when `--live` is absent.* A case written for a model's
  answer ("equals billing") checked against the prompt passes or fails for the wrong reason.
- *An ad hoc JSON report.* JUnit XML is what every CI's test tab reads; CTRF (ctrf.io) is the one
  JSON shape that GitHub summaries, Slack reporters and dashboards already read from many runners.
  Assertion detail rides in CTRF's `extra`.
- *A JSON Schema validator that fetches remote `$ref`s.* `jsonschema` is built without
  `resolve-http`: a schema in an eval file must not make `eval` reach the network.

**Not yet:** comparing against the base branch and commenting the difference on the pull request,
which the strategy calls for (built in D-045, as a render diff rather than a report diff). Running `eval --json` on both checkouts and diffing the two CTRF files
is the mechanism; the GitHub Action that does it is phase 4. Nunjucks-style `{{var}}` inside
assertion values, `file://` vars and per-case `options` are also absent, and fail loudly if used.

**Why:** a prompt change is a code change with no compiler to catch a regression in meaning. The
cheapest guard is a set of cases committed next to the prompt and run on every pull request, and
it has to run in a CI job with no secrets — which is why offline is the default and not a mode.

**Would invalidate this:** promptfoo changing its test-case shape incompatibly, or a standard
eval-case format emerging that the major tools adopt. Then the file follows it.

---

## D-042 · The monitor decides, promptfs acts: rollback and promotion are Git commits

**Date:** 2026-12-07 · **Status:** proposed · **Touches:** invariants 1 and 5, managed-repo contract, D-026, D-031, D-038

promptfs never judges whether a canary is worse. The customer's monitor does, from the `promptfs.*`
attributes (D-038), and tells promptfs to act: an Alertmanager-format webhook on the server, or
`promptfs-server rollback` / `promote` from a script or CI job. Acting means rewriting
`.promptfs/deployments.yaml` at the control ref and publishing it as a pull request (default) or a
commit, as the prompt's `rollout.apply: pull_request | commit` declares. A CLI `--mode` overrides it;
a webhook cannot.

- **Stable and canary.** The first target of a deployment is its stable target; every other is a
  canary. `rollback` sets the named canary, or every canary, to weight 0, and refuses the stable
  target. `promote --weight N` moves one canary to N and gives the difference to the stable target,
  so the total is unchanged; `promote` alone makes the canary the stable target and removes its
  entry.
- **Text edits, not re-serialisation.** The file is parsed by a YAML 1.2 event parser
  (`saphyr-parser`) that reports each scalar's position, and only those bytes are replaced. The
  input must load in the core before the edit and the output after it (D-031).
- **Idempotent.** A canary already at 0 writes nothing. A pull request goes on a branch named after
  the action, prompt and environment, force-pushed, so a repeated alert updates one pull request.
- **The webhook is framework-free.** `rollout::alertmanager::handle(body, token_environment,
  executor)` parses and acts; the HTTP handler (proposed route `POST /v1/webhooks/alertmanager`, the one `docs/monitoring/`
  configures) authenticates, calls it, and answers with its status:
  400 malformed, 403 an alert outside the token's environment (nothing runs), 503 a transient
  failure so Alertmanager retries, 422 a permanent one, 200 otherwise. Only `firing` alerts with a
  `promptfs_prompt` label act, and only as rollback.

**Rejected:** promptfs computing error ratios or significance itself — it would need to store
metrics (D-001) and would duplicate what Datadog, Grafana or Langfuse already do well. A runtime
kill switch in the server — state outside Git (invariant 1), invisible to SDKs on snapshots, and
unaudited. Re-serialising the YAML with serde — drops every comment and reformats the file the
author reviews. `yaml-edit` (lossless CST) — younger and far less used than `saphyr-parser`, for an
edit that only replaces scalars. Marking the stable target with a new field — a contract change for
a fact the order already states, and the documented example already puts it first. Triggering
promotion from an alert, or from a resolved one — promotion needs more evidence than rollback, and a
silent alert is not evidence. Shelling out to `git` or `gh` — AGENTS.md: `git2` only, and a server
image has neither binary.

**Why:** the rollback is a commit, so it is audited, reviewable, rebuildable from Git and reaches
every SDK by the path that already exists (invariant 5); D-034's no-backwards rule admits it because
a revert is a new commit. Alertmanager's payload is what Prometheus and Grafana already emit and
what Datadog can be made to emit, so no monitor needs a promptfs-specific integration.

**Would invalidate this:** customers needing rollback faster than a Git round trip (push, webhook,
bundle). Then the answer is a shorter path for the same commit, not state outside Git. Or a
provider other than GitHub: the `PullRequests` trait is where it plugs in.

---

## D-043 · The TypeScript SDK is a thin wasm-bindgen module plus plain TypeScript

**Date:** 2026-12-07 · **Status:** accepted · **Touches:** D-010, D-011, D-034, D-038, D-039, invariants 2, 4 and 8

`crates/promptfs-wasm` is the twin of `promptfs-py`: a `Bundle` that parses bundle JSON, loads it
through `LoadedBundle` and renders. Variables go in as JSON; the result comes back as one JSON
envelope, `{"ok": …}` or `{"error": {"kind", "message"}}`, which the SDK turns into a frozen `Result`
or a typed error (`PromptNotDeployed`, `PromptBroken`, `RenderFailed`, `InvalidBundle`, all
`PromptFSError`). Everything else is TypeScript in `sdks/typescript`, published as `promptfs` on
npm, with the Python SDK's API in JavaScript's idiom: `render`/`renderMessages(prompt, variables,
{ routingKey })`, `load`, `reload`, `onRender`, `feedback`, and camelCase fields (`resolvedRef`,
`bundleVersion`, `sourceOid`). The wire names stay snake_case; only the JS surface is camelCase.

One `--target web` build of the glue serves both runtimes through conditional `exports`. The Node
entry instantiates the module synchronously on import (`initSync` over the `.wasm` bytes), so
`new Client(...)` and `Client.fromFile(...)` work at once, as in Python. The browser entry exports
`init()`, which must resolve before the first `Client`, because browsers compile wasm asynchronously.

The routing key follows invariant 4: explicit, then the OpenTelemetry trace id, then
`withRoutingKey(key, fn)` (Node's `AsyncLocalStorage`, the counterpart of a contextvar), then a
random key with one `process.emitWarning`. The browser has no context hop: there is no equivalent
of `AsyncLocalStorage` there, and a stack-based imitation would silently lose the key at the first
`await`. Telemetry uses the OpenTelemetry API as an optional peer dependency: Node finds it itself,
a browser passes `trace` in `opentelemetry`. Same switches and events as D-039.

The module is built with a dedicated `wasm` cargo profile (`opt-level = "z"`, LTO) and its `name`
section dropped after `wasm-bindgen`: 2.1 MB → 0.9 MB, 315 KB gzipped.

**Rejected:** `serde-wasm-bindgen` or `js-sys` to pass JS objects and throw JS errors from Rust — two
dependencies for an unmeasured gain; the JSON crossing is marked `ponytail:` as in D-039. Separate
`nodejs` and `web` builds — two copies of a 0.9 MB module in the package for no behaviour difference.
Inlining the module as base64 — a third larger and defeats streaming compilation. `wasm-pack` — it
wraps `wasm-bindgen-cli` and writes its own `package.json`, which we want to own. `wasm-opt` — a
binaryen dependency for the last ~15%; it is the upgrade if size matters.

**Why:** the boundary keeps invariant 8 structural — JavaScript never renders — and the parts that
are about JavaScript stay idiomatic and testable with `node --test`. Same API shape as Python means
one set of docs and one mental model across languages.

**Would invalidate this:** a profile showing the JSON crossing matters next to a model call, or a
runtime the `web` target cannot load. Then the module changes; the TypeScript API does not.

---

## D-044 · One binary, `promptfs`; no server by default, and `serve` is optional

**Date:** 2026-12-07 · **Status:** accepted · **Supersedes:** D-015's choice of binary ·
**Touches:** D-036, D-037, invariant 5, architecture §5.1

The crate `promptfs-server` is now `promptfs`, and its binary is `promptfs`. Every command lives
on it — `check`, `render`, `eval`, `bundle`, `rollback`, `promote` — and the server is one more
subcommand, `promptfs serve`, behind a default-on cargo feature `server`. `axum`, `tokio` and
`moka` land behind that feature, so `--no-default-features` builds a CLI with no HTTP stack.

**No server is the default way to run.** Git is the store. `promptfs bundle --env <env>` opens
the repository (bare or not) through `git2`, reads `deployments.yaml` at the control ref and each
active target's prompt at its own ref, and writes the bundle with the core's `build_bundle`
(D-037) — the same bytes `GET /v1/bundle` will serve. CI writes it next to the app or publishes it;
the SDK loads it (`Client.fromFile` / the Python equivalent) and routes and renders in-process. A
broken prompt still ships as an error entry (D-007) and the command exits 1, so a deploy job stops
instead of shipping it unnoticed.

**The server adds only what a file cannot do:** REST and MCP for clients with no SDK, live reload
(webhook → rebuild → SSE, invariant 5), and the Alertmanager webhook behind `rollback`. Without it a
new bundle reaches an app with the app's next deploy, and invariant 5 does not apply.

**Rejected:**
- *Keeping `promptfs-server` as the name.* The name told users a server was required, and the
  commands they run most never touch one.
- *A separate `promptfs-cli` crate and binary.* Two artifacts to install and version for one code
  base; the feature flag gives the lean build without a second binary.
- *Making `promptfs pull` (fetch from a running server) the build-time path.* It needs the server
  the default mode does not have. `pull` stays for teams that run one.
- *SDKs reading the Git repository directly at runtime.* Links `libgit2` into every app process —
  the cost the core's dependency boundary exists to avoid — and needs Git credentials there.

**Why:** the user's mental model is right: without a backend there is no server, and Git is the
database. A product that is "a prompt manager with no database" should not need a long-running
process to serve a file.

**Would invalidate this:** most adopters needing live reload from day one. Then `serve` becomes the
documented default, still optional, and nothing in the formats changes.

---

## D-045 · Pull-request review: `promptfs diff` plus a composite GitHub Action

**Date:** 2026-12-07 · **Status:** accepted · **Touches:** D-036, D-041, D-044

GitHub shows a prompt's *source* diff. A reviewer also needs what the change *does*: the text a
model will receive, the settings that travel with it, and whether the cases next to the prompt
still pass. `promptfs diff BASE HEAD` compares two checkouts — the pull request's base, checked out
beside the head — and writes that as Markdown:

- prompts added, removed and changed (source or eval file), and `deployments.yaml` as a diff;
- the settings that changed: `model`, `temperature`, each `config` key, `inputs`, `superseded_by`;
- each head eval case's offline verdict next to the base's, matched by case name, with a case
  that passed on the base and fails on the head flagged as a regression;
- each head case's `vars` rendered by the head prompt, diffed against the same `vars` rendered by
  the base prompt. Same input on both sides: the diff is the change's effect, nothing else.

It exits 1 when a head prompt does not compile or a case regressed, and 0 otherwise.

The action is `action.yml` at the repository root, so `uses: netsirius/promptfs@<ref>` works with
no marketplace step. It is composite: it builds the CLI from its own checkout (no server feature),
runs `check`, `eval` (JUnit to a file) and, in a pull request, `diff` against the base in a
`git worktree`. It writes the review to the job summary and to one pull-request comment, found by
the `<!-- promptfs-review -->` marker and edited on each push. It fails the job at the end if any
step failed, so every step runs.

**Privacy.** The rendered text comes from eval `vars`, which are committed test data, so posting
it adds nothing that is not already in the repository. Caller data never reaches `diff`.

**Rejected:**
- *Diffing two CTRF reports* (D-041's "not yet"). It gives verdicts but not the render, and the
  render is what a reviewer reads.
- *Rendering without cases* (from defaults or placeholders). A missing input fails the render by
  design (D-029). Placeholder values would show the reviewer text no caller sends.
- *A JavaScript or Docker action.* JavaScript means a Node build of our own. Docker means an image
  to publish, and it is Linux only. A composite action reuses the one binary.
- *A new comment per push.* A busy pull request would collect a wall of stale reviews.

**Not yet:** a prebuilt binary per release, so the action downloads instead of compiling (about a
minute, cached by `rust-cache` when the workflow uses it). Also `--live` cases in the action, which
need the author's provider secrets in CI.

**Would invalidate this:** GitHub rendering prompt diffs natively, or the managed-repo contract
gaining a non-eval place for sample inputs.

---

## D-046 · `promptfs import`: dotprompt, Prompty and Langfuse, faithful or refused

**Date:** 2026-12-07 · **Status:** accepted · **Touches:** D-033, D-035, D-040, D-045

`promptfs import dotprompt|prompty|langfuse FILE... [--namespace NS] [--out DIR] [--force]` writes
each source prompt as `prompts/<NS>/<name>.prompt.md`. Every result is compiled by the core before
it is written, and an existing file is kept unless `--force`.

**Faithful or refused.** An import either renders what the source rendered, or it fails and names
the construct and its line. Nothing is translated "approximately", because an approximate prompt is
found in production. The tests render each imported prompt with the core and compare messages.

- **dotprompt.** The Handlebars body becomes Jinja:
  - interpolation, `#if` / `#unless` / `#each` with `else`, and `ifEquals` / `unlessEquals`;
  - `this`, `@index`, `@first`, `@last`, and `@key`, which rewrites the loop over `|items`;
  - `@root`, whitespace control `~`, comments, and `\{{` escapes;
  - `{{role "…"}}`, with `model` mapped to `assistant`, and `{{history}}` as `history(messages)`.

  Inside `#each`, a bare name that is not a declared input is read as the item's field, which is
  how Handlebars resolves it. Picoschema and JSON-Schema inputs become D-033 inputs. An enum
  becomes `string`, with its values listed in the description. `input.default` becomes defaults,
  and `config.temperature` becomes `temperature`. The other `config` keys are kept as `config`.
  `output`, `tools`, `metadata` and namespaced keys are kept as `x-dotprompt-*` (D-040).

  Refused: partials, `#with`, `json`, `media`, `section` and custom helpers.
- **Prompty.** Both layouts are read. The model comes from `model.id` or
  `model.configuration.{name, azure_deployment}`, and `model.options` / `model.parameters` become
  `temperature` and `config`. `inputs` is read as a map or as a list. `system:` / `user:` /
  `assistant:` lines become `role()`, and `developer:` becomes `system`. A `thread` input becomes
  `history()`. `sample` and per-input samples become an `.eval.yaml` case with no assertions, so
  `diff` shows the render (D-045).

  Connection settings are dropped with a note, because a key may be written inline (invariant 2).
  Mustache bodies go through the Handlebars converter. `tool:` and `function:` messages are
  refused.
- **Langfuse.** The input is the API's prompt object, a list of them, or a `{data: [...]}` page.
  `{{var}}` becomes a string input. Chat messages become `role()`, and a placeholder becomes
  `history(<name>)` with an array input. Every other brace sequence is escaped, because Langfuse
  prints it as written. A folder name (`a/b/name`) becomes the namespace. `config.model` and
  `config.temperature` become fields. Labels, tags and the version are kept as `x-langfuse-*`.

An input named `role` or `history` would hide the template function. A placeholder or thread with
that name is renamed `chat_<name>`, with a note. A declared input with that name is refused.

**Rejected:**
- *Importing into a second template engine.* That would be a second render implementation
  (invariant 8). The body is converted once, at import, into the one engine.
- *Adding `tojson` to the core to translate `{{json x}}`.* Core features are public template
  surface (D-018). It is the first candidate if importers ask for it.
- *An OpenAI importer.* OpenAI's stored prompts are not a file format with a stable export. It is
  revisited when one exists.

**Why:** the cheapest adoption path is "bring the prompts you already have". The three formats
cover the file-based tools we compete with (dotprompt, Prompty) and the most used hosted registry
(Langfuse).

**Would invalidate this:** a format adding control flow that has no Jinja equivalent. Then that
construct joins the refused list, by name.

---

## D-047 · Framework adapters are modules of the SDKs, not packages, and return the framework's types

**Date:** 2026-12-07 · **Status:** accepted · **Touches:** D-033, D-038, D-039, D-043

The roadmap called for adapters "in separate packages". They ship as modules of the SDK instead:

- **Python.**
  - `promptfs.openai` gives `chat_completion_args`, `responses_args` and `chat_messages`, as plain
    dicts with no dependency.
  - `promptfs.langchain` gives `to_messages`, and `prompt_runnable`, a Runnable that returns a
    `ChatPromptValue` and composes with `|` like a `ChatPromptTemplate`. It is the
    `promptfs[langchain]` extra (`langchain-core`).
  - `promptfs.llamaindex` gives `to_chat_messages`. It is the `promptfs[llamaindex]` extra
    (`llama-index-core`).
- **TypeScript.** `openAIChatArgs`, `openAIResponsesArgs`, `openAIMessages` and `aiSdkArgs`
  (Vercel AI SDK), all plain objects.

**The rules every adapter follows:**
- A `render()` body is one user message (D-035).
- For OpenAI, the prompt's `model`, `temperature` and `config` go in as written (D-033), and any
  argument the caller passes wins. The AI SDK gets `messages` and `temperature` only, because its
  option names differ from the providers' own.
- The version is not put on the messages. LlamaIndex's OpenAI integration sends
  `additional_kwargs` to the API as they are, and LangChain integrations vary. Attribution stays
  on the span the client already stamps (D-038).

**Rejected:**
- *A package per framework* (`promptfs-langchain`, …). Each would be a release, a version matrix
  and a PyPI name to keep, for files of twenty lines. Optional imports give the same isolation:
  `import promptfs` loads no framework, and a test checks it.
- *A LangChain `BasePromptTemplate` subclass.* Its API (`input_variables`, `partial`, `format`)
  assumes the template is LangChain's to render. A Runnable over the client keeps routing and
  telemetry in one place.
- *Depending on `openai` or `ai`.* They are only needed to build an argument dict.

Also in this change: the Python binding now reports `temperature` as the shortest decimal of the
f32, so `0.1` is `0.1` and not `0.10000000149011612`. This matches the TypeScript SDK.

**Would invalidate this:** an adapter growing past a thin conversion, for example LangChain
callbacks or a LlamaIndex `PromptTemplate` with its own lifecycle. That adapter then moves to its
own package.

---

## D-048 · Segments are `strategy: match` with ordered `when` rules; `experiment` names the test

**Date:** 2026-12-07 · **Status:** accepted · **Touches:** D-030, D-031, D-032, D-037, D-038,
D-042, the managed-repo contract, the bundle format (additive)

**The file.** An environment entry may say `strategy: match`. It then has `rules`: an ordered list
of `when` (attribute name → a string, or a list of strings) with that rule's own weighted
`targets`. Its `targets` remain, as the default for every request no rule matches.
- The first rule whose `when` entries all hold wins.
- An entry holds when the caller passed that attribute with one of the listed values. A missing
  attribute never matches.
- The rule's targets are then picked by the same key and bucket as always (D-030, D-032). A
  key therefore keeps its position across sets with the same weights, and a customer moved into
  a segment keeps its side of the canary.

`experiment:` is optional on any strategy. It names what the deployment measures and travels on
every render as `promptfs.experiment`, the attribute D-038 reserved for it.

**Refusals.** These fail the file (D-031):
- `rules` under a weighted strategy (a typo for `match`, or a file written for a newer reader);
- `match` without rules;
- an empty `when`;
- a non-string value. Attributes arrive as text, so a YAML `1` would be a rule that never fires.

In a bundle, a strategy the SDK does not know, or rules under `weighted`, break that prompt alone
(D-007). This holds whatever the format number says, because a weighted pick of a `match`
deployment would silently send every segment to the default. `rollback` and `promote` refuse a
segmented deployment: moving only the default weights would leave a segment serving the version
the monitor asked to remove (D-042).

**The API.** The SDKs take `routing_attributes` / `routingAttributes`, a map of strings, next to
the routing key, and expose `result.experiment`. The core takes them as borrowed pairs with no
allocation (invariant 6). They are caller data: never logged, never in an error, never on a span
(invariant 2). Only the experiment name, which comes from the file, is stamped.

**The bundle.** `rules` and `experiment` are added only when present, and `strategy` is `match`
when there are rules. A bundle without them is byte for byte what it was, with the same version.

**Rejected:**
- *Rules as an extra key under the weighted strategy.* An older reader tolerates unknown keys
  (D-021) and would route everyone by weight. A new strategy value is what D-031 makes older
  readers refuse.
- *Expressions in `when`* (`plan != free`, ranges, regexes). This is a small language to freeze in
  the contract. Lists of values cover segments by plan, country and tenant, which is what was
  asked. `not` is the first candidate if needed.
- *Separate bucket spaces per rule.* A customer moving into a segment would land on an unrelated
  side of that segment's canary.
- *Reading attributes from the variables.* Variables are the template's inputs. Routing on them
  would make renaming an input change who gets which version.

**Why:** "tenant X always on v2" and "pro customers try the new tone" are the two requests weight
alone cannot express, and the strategy document scheduled them for v0.4.

**Would invalidate this:** a need for percentage rollouts inside a segment keyed by something
other than the routing key, or for overlapping experiments. Then a rule grows its own key or
experiment, additively.

---

## D-049 · `knowledge()`: OKF concepts read at the prompt's commit, named by literals

**Date:** 2026-12-07 · **Status:** accepted · **Touches:** D-040, D-037, D-008, managed-repo contract

D-040 scheduled `{{ knowledge("path/concept") }}` for v0.4. This is its shape.

- **Where concepts live.** `knowledge/<id>.md`, where the id is the path without `.md`, as OKF
  defines a concept id. An id is plain relative path segments, and OKF's reserved `index` and `log`
  are refused. A concept needs what OKF requires: frontmatter with a non-empty `type`. Everything
  else in the frontmatter is ignored.
- **What is inserted.** The body, without its frontmatter and without the blank lines around it.
  The template author decides the spacing around the call. A NUL becomes U+FFFD, as caller data
  does, so a concept cannot forge a role (D-035).
- **Which commit.** The prompt's own commit. The bundle builder reads the concept at the commit the
  target resolved to, never at the control ref or the tip. `check`, `render`, `eval` and `diff`
  read it from the same working tree as the prompt. A concept edit reaches production through a
  new prompt ref, reviewed by the same `diff` as a prompt edit.
- **Literals only.** `knowledge()` takes the id, and optionally a tier, as string literals. A scan of
  the body's `{{ }}` and `{% %}` tags finds every call before anything renders. That is how the
  builder reads exactly those files, and how `check` fails on a missing one. A dynamic argument
  is a compile error with its line, not a render-time hole.
- **Trust tiers.** A second argument names the weakest tier accepted: `unverified`,
  `machine-confirmed` or `human-reviewed`. The tier is derived from the concept's `verified`
  entries as OKF defines it: any `human:` actor makes it human-reviewed. A concept below the tier
  asked fails the compile, so it fails `check`, and the bundle ships that prompt as broken (D-007).
- **The bundle.** Each target gains `knowledge`, a map from id to concept file. It is present only
  when the source calls `knowledge()`, so existing bundles keep their bytes and their version.
  An older SDK has no `knowledge` function, so that prompt's renders fail with an unknown function
  error. It never renders the prompt with the policy missing.
- **The core's reads.** `build_bundle` takes a `SourceReader` with two reads: a file at a ref, and
  a file at a commit. The core still does no I/O. It decides what to read, and the caller reads
  it.

**Rejected:**
- *Reading concepts at the control ref.* A concept edit merged to main would change every deployed
  prompt at once, outside any canary.
- *Shipping the whole `knowledge/` tree.* Bundle size would follow the knowledge base, not the
  prompts.
- *Declaring concepts in the frontmatter.* That is a second list to keep in sync with the body, and
  the body is what the reviewer reads.
- *Checking the tier at render time.* The tier comes from the repository, not from the call. Failing
  before the deploy is the point.

**Why:** policies, FAQs and product facts are already written as OKF concepts next to the code.
Inserting them by reference keeps one copy, and versioning them with the prompt keeps a canary
honest about what it is testing.

**Would invalidate this:** OKF changing how a concept id or `verified` is defined before 1.0. The
scan and the tier rule are the two places to follow it.

---

## D-050 · Shared partials: `partials/<id>.jinja`, loaded by literal, read at the prompt's commit

**Date:** 2026-12-07 · **Status:** accepted · **Touches:** D-049, D-035, managed-repo contract

Prompts in a repository repeat the same tone, the same safety paragraph, the same signature.
Jinja already has the statements for sharing them. This decision says where the shared files
live and how they travel.

- **Statements.** `include`, `import`, `from … import` and `extends` all load a partial by id. The id
  is a string literal. A partial named by an expression or a list is a compile error with its line,
  for the same reason as `knowledge()` (D-049): the builder has to know the files before rendering.
- **Files.** `partials/<id>.jinja`, plain Jinja with no frontmatter. Not `.md`: an OKF consumer
  reading the repository would take a Markdown file with no `type` for a broken concept (D-040).
  Not under `prompts/`: `check` compiles every `*.prompt.md` there as a prompt, and a partial is
  not one.
- **Which commit.** The prompt's own commit, like concepts, and from the same working tree for
  `check`, `render`, `eval` and `diff`. Editing a partial changes production only through a new
  prompt ref, so a canary of the prompt is a canary of its partials.
- **What a partial may do.** Anything a body may: load other partials (followed transitively, each
  read once), call `role()` and `history()` (D-035), and call `knowledge()`. A partial that does
  not compile is reported in its own file and line.
- **The bundle.** Each target gains `partials`, id → text, only when it loads any, under the same
  additive rule as `knowledge`.

**Rejected:**
- *Partials under `prompts/_shared/`.* They would be checked as prompts, or need an exception to the
  glob that every tool would have to copy.
- *Reading partials at the control ref.* One edit would reach every deployed prompt at once, outside
  any canary. This is the same argument as for concepts.
- *Dynamic includes.* `include` of a variable cannot be bundled without shipping the whole directory.
  When a prompt needs a choice, it writes `{% if %}` around literal includes.

**Why:** the handlebars importer refuses partials (D-046), and the other prompt managers people
migrate from all have them. Reusing minijinja's own statements adds no syntax to learn.

**Would invalidate this:** a need to share partials across repositories. That is D-024's limit too,
and it would be solved for both at once.

---

## D-051 · A ref is a name; a commit SHA is an output, never an input

**Date:** 2026-12-08 · **Status:** accepted · **Touches:** managed-repo contract, task 7

`resolve_ref` takes a `GitRef` (`tags/…` or `heads/…`) and resolves branches, lightweight tags
and annotated tags alike. Commit SHAs appear in output (`commit`, `from_commit`), and reading at a
known commit (such as a concept or partial at its prompt's commit) goes through the object id
directly (`read_at_commit`), not through `resolve_ref`.

**Rejected:**
- *`commit/<40 hex>` as a target ref in `deployments.yaml`.* It widens the public contract forever
  (D-008) and reads worse than a tag.
- *A ref-or-SHA string parameter on `resolve_ref`.* No input path carries a SHA today, so it would
  have no caller — and a `&str` cannot say at the type level that it wants `tags/v1.2.0` and not
  `v1.2.0`.

**Why:** no input carries a SHA; accepting one later is additive, while withdrawing it is impossible
once a wheel ships.

**Would invalidate this:** teams needing to pin an exact commit without tagging it. Then add
`commit/<sha>` additively.

---

## D-052 · The server renders from bundles loaded at startup; no Git on the request path

**Date:** 2026-12-08 · **Status:** accepted · **Touches:** architecture §5.2, D-044, D-011, invariants 2, 4, 6, consumer contract

At startup, `promptfs serve` builds one bundle per declared environment through `bundle::build_all`
— the same builder `promptfs bundle` uses (D-037) — and loads each into `promptfs_core::LoadedBundle`.
A `POST /v1/prompts/render` request only looks up the environment's `LoadedBundle`, resolves the
target and renders inline in microseconds. Neither `git2` nor `moka` is touched on the request
path, and `git2::Repository` (`Send`, not `Sync`) never outlives the startup build. Picking up new
commits requires restarting the server; phase-2 webhook invalidation will rebuild a fresh
`LoadedBundle` inside `spawn_blocking` and swap it atomically, never backwards (D-034).

- **Routing key.** Explicit `routing_key` field first; otherwise the trace id from a valid W3C
  `traceparent` header; otherwise `400` (`missing_routing_key`). Never a random key on HTTP, so
  retries cannot silently land on another version.
- **Response and error shape.** The response matches the Python SDK result (`body` or `messages`,
  `model`, `temperature`, `config`, `prompt`, `environment`, `resolved_ref`, `commit`, `blob`,
  `bundle_version`, `source`). Errors are JSON: `404` when the environment or prompt is not
  deployed, `422` for a broken prompt (with `file` and `line`), and `400` for a missing or
  wrong-typed input (naming the input, never its value).

**Rejected:**
- *A per-target `moka` cache with `git2` reads on a miss.* Keeps Git and blocking I/O on the
  request path and introduces a second loading path beside the SDKs' `LoadedBundle`.
- *Generating a random routing key for HTTP callers.* A retried request could silently switch
  prompt versions.
- *Returning only the minimal seven fields (`body`, `model`, `temperature`, `resolved_ref`,
  `commit`, `bundle_version`, `source`).* HTTP callers would lose `config`, `blob`, `prompt` and
  `environment`, which SDK callers already receive.

**Would invalidate this:** a repository whose environment bundles do not fit in memory, or one
where building every environment at startup becomes too slow.

---

## D-053 · `GET /v1/bundle`: startup bytes, quoted-version ETag, optional `format`

**Date:** 2026-12-08 · **Status:** accepted · **Touches:** consumer contract, architecture §5.3, D-037, D-052, D-026, D-008

`GET /v1/bundle?env=<env>[&format=<n>]` serves the exact bytes `promptfs bundle` writes (both call
`bundle::to_json`, D-037), pre-built at startup per environment (D-052).

- **`env`.** Required; missing or empty is `400`. An environment `deployments.yaml` does not declare
  is `404`.
- **`format`.** Optional; when omitted, the server returns `BUNDLE_FORMAT` (currently `1`).
  When present, any integer `>= 1` serves `min(n, BUNDLE_FORMAT)`; `0` or a non-integer is `400`
  (`unsupported_format`).
- **ETag and conditional GET.** Responses carry `ETag: "<version>"` (strong, quoted) and
  `Cache-Control: no-cache`. A request whose `If-None-Match` matches (exact, `W/` weak form,
  comma-separated list, or `*`) returns `304 Not Modified` with an empty body.
- **Scope.** No `?namespace=` filter and no authentication yet (loopback only, D-026); both are
  additive later.

**Rejected:**
- *Requiring `format` on every request.* Penalises `curl` and simple callers while only one bundle
  format exists.
- *A weak ETag (`W/"…"`).* The served bytes are exact and deterministic, not a semantic equivalent.
- *Adding `?namespace=` now.* Additive later without breaking clients, with no current caller.

**Would invalidate this:** a second bundle format (the server would keep one serialized payload per
supported format), or proxies that ignore `Cache-Control: no-cache`.

