// Loads the browser entry point in headless Chromium, the way a bundler-free page would, and
// checks that the async init and a render work. Needs Playwright with a Chromium installed.
import assert from "node:assert/strict";
import { readFile } from "node:fs/promises";
import { createServer } from "node:http";
import { extname, join, normalize } from "node:path";
import { fileURLToPath } from "node:url";
import { createRequire } from "node:module";

const root = fileURLToPath(new URL("../..", import.meta.url));
const types = { ".html": "text/html", ".js": "text/javascript", ".mjs": "text/javascript", ".wasm": "application/wasm" };

const server = createServer(async (request, response) => {
  const path = normalize(join(root, new URL(request.url, "http://x").pathname));
  if (!path.startsWith(root)) return response.writeHead(403).end();
  try {
    const body = await readFile(path);
    response.writeHead(200, { "content-type": types[extname(path)] ?? "application/octet-stream" }).end(body);
  } catch {
    response.writeHead(404).end();
  }
});
await new Promise((resolve) => server.listen(0, "127.0.0.1", resolve));
const { port } = server.address();

const { chromium } = createRequire(import.meta.url)("playwright");
// Lets a machine with a preinstalled Chromium skip `playwright install`.
const executablePath = process.env.PROMPTFS_CHROMIUM;
const browser = await chromium.launch(executablePath ? { executablePath } : {});
try {
  const page = await browser.newPage();
  page.on("console", (message) => console.log(`[browser] ${message.text()}`));
  await page.goto(`http://127.0.0.1:${port}/test/browser/page.html`);
  const outcome = await page.waitForFunction(() => window.outcome).then((handle) => handle.jsonValue());
  assert.equal(outcome.error, undefined, outcome.error);
  assert.equal(outcome.refusedBeforeInit, true);
  assert.equal(outcome.environment, "production");
  assert.ok(outcome.body.includes("a & b"), "autoescape must stay off in the browser too");
  assert.ok(["tags/v1.2.0", "heads/exp"].includes(outcome.resolvedRef));
  assert.equal(outcome.notDeployed, true);
  console.log("browser check passed:", JSON.stringify(outcome));
} finally {
  await browser.close();
  server.close();
}
