"use strict";
// Credential-free source oracle, not a test of Rust inference or hosted Groq.
const {test} = require("node:test");
const assert = require("node:assert/strict");
const path = require("node:path");
const {pathToFileURL} = require("node:url");
const fixtures = require("./fixtures/groq-request-contract.json");
const root = process.env.OMNI_NODE_REFERENCE || process.cwd();
const oracle = import(pathToFileURL(path.resolve(root,"open-sse/config/providerFieldStrips.ts")).href);
for (const row of fixtures) test("original Groq request adapter: " + row.name, async () => {
  const {stripGroqUnsupportedFields} = await oracle;
  const unchanged = structuredClone(row.request);
  assert.deepEqual(stripGroqUnsupportedFields(row.request,row.upstreamModel),row.expected);
  assert.deepEqual(row.request,unchanged,"adapting the upstream copy must not affect retries or other accounts");
});
