// Run from sdks/typescript after `npm run build`:  node examples/node.mjs
// In an app, `import { Client } from "promptfs"` instead of the relative path.
import { Client, PromptFSError, withRoutingKey } from "../dist/node.js";

// Read once at startup: a missing or invalid bundle fails here, not on the first request.
const client = Client.fromFile(new URL("./promptfs.bundle.json", import.meta.url));
console.log(`serving ${client.environment} at ${client.bundleVersion}`);

client.onRender((result, elapsedMs) => {
  // Never receives the variables: safe to log.
  console.log(`  rendered ${result.prompt}@${result.resolvedRef} in ${elapsedMs.toFixed(3)} ms`);
});

// One request. With OpenTelemetry the trace id would be the routing key; here the request id is.
await withRoutingKey("request-1234", async () => {
  const p = client.renderMessages("support/reply", { question: "Where is my order?" });
  console.log(`model=${p.model} temperature=${p.temperature} max_tokens=${p.config.max_tokens}`);
  console.log(p.messages);
  // Hand p.messages to your LLM client; put p.attributes() on the span if you create one later.
});

// The same key always resolves the same version, so a retry is consistent.
const a = client.render("support/reply", { question: "Hi" }, { routingKey: "user-42" });
const b = client.render("support/reply", { question: "Hi" }, { routingKey: "user-42" });
console.log(`retry stable: ${a.resolvedRef === b.resolvedRef} (${a.resolvedRef}, commit ${a.commit})`);

try {
  client.render("support/reply", {}, { routingKey: "k" });
} catch (error) {
  if (!(error instanceof PromptFSError)) throw error;
  console.log(`${error.name}: ${error.message}`); // names the input, never a value
}
