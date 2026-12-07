import assert from "node:assert/strict";
import { mkdtempSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { afterEach, beforeEach, describe, test } from "node:test";

import { context, trace } from "@opentelemetry/api";
import { AsyncLocalStorageContextManager } from "@opentelemetry/context-async-hooks";
import {
  BasicTracerProvider,
  InMemorySpanExporter,
  SimpleSpanProcessor,
} from "@opentelemetry/sdk-trace-base";

import * as promptfs from "../dist/node.js";
import { Client, withRoutingKey } from "../dist/node.js";
import { bundle, SECRET } from "./fixture.mjs";

const spans = new InMemorySpanExporter();
context.setGlobalContextManager(new AsyncLocalStorageContextManager().enable());
trace.setGlobalTracerProvider(
  new BasicTracerProvider({ spanProcessors: [new SimpleSpanProcessor(spans)] }),
);
const tracer = trace.getTracer("test");

function inSpan(fn) {
  const result = tracer.startActiveSpan("llm-call", (span) => {
    try {
      return fn(span);
    } finally {
      span.end();
    }
  });
  return result;
}

const client = () => new Client(bundle());

/** A key the 90 % slice owns, found by asking, never assumed. */
function stableKey(c) {
  for (let i = 0; ; i++) {
    const key = `k-${i}`;
    if (c.render("support/classifier", { user_input: "x" }, { routingKey: key }).resolvedRef === "tags/v1.2.0") {
      return key;
    }
  }
}

describe("rendering", () => {
  test("render returns the body and the attribution", () => {
    const c = client();
    const p = c.render("support/classifier", { user_input: "Where is my order?" }, { routingKey: "k-1" });
    assert.ok(["tags/v1.2.0", "heads/exp"].includes(p.resolvedRef));
    assert.equal(p.commit, { "tags/v1.2.0": "aaa", "heads/exp": "bbb" }[p.resolvedRef]);
    assert.equal(p.bundleVersion, c.bundleVersion);
    assert.match(p.body, /Where is my order\?/);
    assert.equal(p.messages, null);
  });

  test("the same key always gets the same version", () => {
    const c = client();
    const first = c.render("support/classifier", { user_input: "x" }, { routingKey: "trace-42" });
    for (let i = 0; i < 20; i++) {
      const again = c.render("support/classifier", { user_input: "x" }, { routingKey: "trace-42" });
      assert.equal(again.resolvedRef, first.resolvedRef);
    }
  });

  test("both versions are reachable by weight", () => {
    const c = client();
    let canary = 0;
    for (let i = 0; i < 400; i++) {
      const p = c.render("support/classifier", { user_input: "x" }, { routingKey: `k-${i}` });
      if (p.resolvedRef === "heads/exp") canary++;
    }
    assert.ok(canary > 10 && canary < 90, String(canary));
  });

  test("renderMessages splits on roles and carries the frontmatter", () => {
    const c = client();
    const p = c.renderMessages("support/classifier", { user_input: "Hi" }, { routingKey: stableKey(c) });
    assert.deepEqual(
      p.messages.map((m) => [m.role, m.content]),
      [["system", "Classify."], ["user", "Hi"]],
    );
    assert.equal(p.body, null);
    assert.equal(p.model, "gpt-4o-mini");
    assert.ok(Math.abs(p.temperature - 0.1) < 1e-6);
    assert.deepEqual(p.config, { max_tokens: 64 });
    assert.equal(p.sourceOid, "b1");
    assert.match(p.source, /^---\nname: classifier/);
  });

  test("a result is immutable", () => {
    const p = client().render("support/classifier", { user_input: "x" }, { routingKey: "k" });
    assert.throws(() => {
      p.commit = "forged";
    }, TypeError);
  });

  test("attributes carry the six promptfs.* names", () => {
    const p = client().render("support/classifier", { user_input: "x" }, { routingKey: "k" });
    assert.deepEqual(Object.keys(p.attributes()).sort(), [
      "promptfs.bundle",
      "promptfs.commit",
      "promptfs.environment",
      "promptfs.prompt",
      "promptfs.ref",
      "promptfs.source_oid",
    ]);
    assert.equal(p.attributes()["promptfs.ref"], p.resolvedRef);
  });
});

describe("errors", () => {
  test("a missing input names the input and never a value", () => {
    assert.throws(
      () => client().render("support/classifier", { other: SECRET }, { routingKey: "k" }),
      (error) =>
        error instanceof promptfs.RenderFailed &&
        error instanceof promptfs.PromptFSError &&
        error.message.includes("user_input") &&
        !error.message.includes(SECRET),
    );
  });

  test("a broken prompt fails only itself", () => {
    const c = client();
    assert.throws(() => c.render("support/broken", {}, { routingKey: "k" }), promptfs.PromptBroken);
    c.render("support/classifier", { user_input: "x" }, { routingKey: "k" });
  });

  test("an undeployed prompt is not found", () => {
    assert.throws(() => client().render("support/nope", {}, { routingKey: "k" }), promptfs.PromptNotDeployed);
  });

  test("a bad bundle fails at construction", () => {
    assert.throws(() => new Client("{}"), promptfs.InvalidBundle);
    assert.throws(() => new Client(new Uint8Array([0xff])), promptfs.InvalidBundle);
  });

  test("a newer bundle format is refused with a message to upgrade", () => {
    const future = JSON.stringify({ ...JSON.parse(bundle()), format: 99 });
    assert.throws(() => new Client(future), /upgrade/);
  });
});

describe("bundle lifecycle", () => {
  test("a bundle file is read at construction", () => {
    const dir = mkdtempSync(join(tmpdir(), "promptfs-"));
    const path = join(dir, "promptfs.bundle.json");
    writeFileSync(path, bundle());
    assert.equal(Client.fromFile(path).environment, "production");
    assert.throws(() => Client.fromFile(join(dir, "missing.json")), { code: "ENOENT" });
  });

  test("reload picks up a newer file and refuses an older one", () => {
    const dir = mkdtempSync(join(tmpdir(), "promptfs-"));
    const path = join(dir, "promptfs.bundle.json");
    writeFileSync(path, bundle());
    const c = Client.fromFile(path);
    writeFileSync(path, bundle({ time: 1_796_515_300, commit: "d00d" }));
    assert.equal(c.reload(), true);
    assert.throws(() => client().reload(), TypeError);
  });

  test("load never goes backwards", () => {
    const c = client();
    assert.equal(c.load(bundle({ time: 1_796_515_300, commit: "d00d" })), true);
    const newer = c.bundleVersion;
    assert.equal(c.load(bundle()), false);
    assert.equal(c.bundleVersion, newer);
  });
});

describe("routing key", () => {
  test("without a key or trace a random key warns once", () => {
    const warnings = [];
    const onWarning = (warning) => warnings.push(warning);
    process.on("warning", onWarning);
    const c = client();
    c.render("support/classifier", { user_input: "x" });
    c.render("support/classifier", { user_input: "x" });
    return new Promise((resolve) => setImmediate(resolve)).then(() => {
      process.off("warning", onWarning);
      assert.equal(warnings.filter((w) => w.message.includes("routing key")).length, 1);
    });
  });

  test("the context key routes like an explicit one, across an await", async () => {
    const c = client();
    const implicit = await withRoutingKey("ctx-7", async () => {
      await new Promise((resolve) => setTimeout(resolve, 1));
      return c.render("support/classifier", { user_input: "x" });
    });
    const explicit = c.render("support/classifier", { user_input: "x" }, { routingKey: "ctx-7" });
    assert.equal(implicit.resolvedRef, explicit.resolvedRef);
  });
});

describe("telemetry", () => {
  beforeEach(() => spans.reset());
  afterEach(() => {
    delete process.env.PROMPTFS_TELEMETRY;
  });

  test("the current span gets the version and an exposure but no values", () => {
    const c = client();
    const [p, traceKey] = inSpan((span) => [
      c.render("support/classifier", { user_input: SECRET }),
      span.spanContext().traceId,
    ]);
    const [finished] = spans.getFinishedSpans();
    assert.equal(finished.attributes["promptfs.prompt"], "support/classifier");
    assert.equal(finished.attributes["promptfs.commit"], p.commit);
    assert.equal(finished.attributes["promptfs.source_oid"], p.sourceOid);
    const exposure = finished.events.find((e) => e.name === "promptfs.exposure");
    assert.equal(exposure.attributes["promptfs.ref"], p.resolvedRef);
    assert.equal(typeof exposure.attributes["promptfs.render.duration_ms"], "number");
    const everything = JSON.stringify([finished.attributes, finished.events]);
    assert.ok(!everything.includes(SECRET));
    // The trace id was the routing key.
    assert.equal(
      c.render("support/classifier", { user_input: "x" }, { routingKey: traceKey }).resolvedRef,
      p.resolvedRef,
    );
  });

  test("telemetry can be switched off", () => {
    process.env.PROMPTFS_TELEMETRY = "off";
    const c = client();
    inSpan(() => c.render("support/classifier", { user_input: "x" }));
    const [finished] = spans.getFinishedSpans();
    assert.ok(!Object.keys(finished.attributes).some((k) => k.startsWith("promptfs.")));
  });

  test("extensions add attributes, listen and record feedback", () => {
    const seen = [];
    const c = new Client(bundle(), { spanAttributes: () => ({ tenant: "acme" }) });
    c.onRender((result, elapsedMs) => seen.push([result.prompt, elapsedMs >= 0]));
    inSpan(() => {
      c.render("support/classifier", { user_input: "x" });
      c.feedback("helpful", 1);
    });
    const [finished] = spans.getFinishedSpans();
    assert.equal(finished.attributes.tenant, "acme");
    assert.deepEqual(seen, [["support/classifier", true]]);
    const evaluation = finished.events.find((e) => e.name === "gen_ai.evaluation.result");
    assert.equal(evaluation.attributes["gen_ai.evaluation.name"], "helpful");
    assert.equal(evaluation.attributes["gen_ai.evaluation.score.value"], 1);
  });

  test("a failing listener never fails the render", () => {
    const c = client();
    c.onRender(() => {
      throw new Error("listener bug");
    });
    c.render("support/classifier", { user_input: "x" }, { routingKey: "k" });
  });
});

describe("adapters", () => {
  test("OpenAI arguments carry the prompt's settings and messages", () => {
    const c = client();
    const p = c.renderMessages("support/classifier", { user_input: "Refund?" }, { routingKey: stableKey(c) });
    const args = promptfs.openAIChatArgs(p);
    assert.deepEqual(args, {
      max_tokens: 64,
      model: "gpt-4o-mini",
      temperature: 0.1,
      messages: [
        { role: "system", content: "Classify." },
        { role: "user", content: "Refund?" },
      ],
    });
    assert.equal(promptfs.openAIChatArgs(p, { temperature: 0 }).temperature, 0);
    assert.deepEqual(promptfs.openAIResponsesArgs(p).input, args.messages);
  });

  test("a body is one user message, and the AI SDK gets messages and temperature", () => {
    const c = client();
    const p = c.render("support/classifier", { user_input: "Refund?" }, { routingKey: stableKey(c) });
    assert.deepEqual(promptfs.aiSdkArgs(p), {
      messages: [{ role: "user", content: "Classify.Refund?" }],
      temperature: 0.1,
    });
  });
});

describe("segments", () => {
  test("routing attributes select a rule, and the experiment travels", () => {
    const data = JSON.parse(bundle());
    const prompt = data.prompts["support/classifier"];
    const proTarget = { ...prompt.targets[0], ref: "heads/pro", commit: "ppp" };
    Object.assign(prompt, {
      strategy: "match",
      experiment: "tone-1",
      rules: [{ when: { plan: ["pro"] }, targets: [proTarget] }],
    });
    const c = new Client(JSON.stringify(data));
    const pro = c.render(
      "support/classifier",
      { user_input: "x" },
      { routingKey: "k", routingAttributes: { plan: "pro" } },
    );
    assert.equal(pro.resolvedRef, "heads/pro");
    assert.equal(pro.experiment, "tone-1");
    assert.equal(pro.attributes()["promptfs.experiment"], "tone-1");
    const other = c.render("support/classifier", { user_input: "x" }, { routingKey: "k" });
    assert.notEqual(other.resolvedRef, "heads/pro");
    assert.equal(other.experiment, "tone-1");
  });
});

describe("knowledge", () => {
  test("a target renders the OKF concepts and partials it ships with", () => {
    const data = JSON.parse(bundle());
    const target = data.prompts["support/classifier"].targets[0];
    target.source = '---\nname: classifier\n---\nPolicy: {{ knowledge("billing/refunds") }}{% include "sign" %}';
    target.knowledge = { "billing/refunds": "---\ntype: policy\n---\n30 days.\n" };
    target.partials = { sign: " -- Support" };
    data.prompts["support/classifier"].targets = [target];
    const c = new Client(JSON.stringify(data));
    assert.equal(c.render("support/classifier", {}, { routingKey: "k" }).body, "Policy: 30 days. -- Support");
  });
});
