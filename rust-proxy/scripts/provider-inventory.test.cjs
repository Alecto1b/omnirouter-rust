"use strict";
const test = require("node:test");
const assert = require("node:assert/strict");
const { inventory } = require("./provider-inventory.cjs");
const result = inventory(process.env.OMNI_NODE_REFERENCE || process.cwd());
const {summary, registry, dashboard, specializedNames, sharedCandidateIds} = result;
const byId = new Map(registry.map(r=>[r.id,r]));
const catalog = new Map(dashboard.map(r=>[r.id,r]));

test("counts unique table slots rather than models, aliases or filenames", () => {
  assert.equal(new Set(registry.map(p=>p.id)).size, summary.sseRegistry);
  assert.equal(new Set(dashboard.map(p=>p.id)).size, summary.catalog);
  assert.equal(new Set(specializedNames).size, summary.lazyNames);
  assert.equal(Object.values(summary.formats).reduce((a,b)=>a+b,0), registry.length);
  assert.equal(Object.values(summary.authTypes).reduce((a,b)=>a+b,0), registry.length);
  assert.equal(summary.lazyNamesMatchingRegistry + summary.sseWithoutExactLazyName, registry.length);
});
test("routes with a shared OpenAI-shaped API and media/transport look-alikes are not conflated", () => {
  for(const id of ["groq","cerebras"]) assert.ok(sharedCandidateIds.includes(id));
  assert.equal(byId.get("ideogram").format,"openai");
  assert.equal(byId.get("ideogram").dashboardLlm,false);
  for(const id of ["ideogram","codex","antigravity","kiro","azure-openai"]) assert.ok(!sharedCandidateIds.includes(id));
  assert.ok(sharedCandidateIds.every(id=>!specializedNames.includes(id) && catalog.get(id).services.includes("llm")));
});
test("uses actual lazy dispatch rather than the declarative executor label alone", () => {
  assert.equal(byId.get("nlpcloud").declaredExecutor,"default");
  assert.equal(byId.get("nlpcloud").exactLazy,true);
  assert.equal(byId.get("kiro").exactLazy,true);
  assert.ok(specializedNames.includes("amazon-q"));
  assert.ok(!byId.has("amazon-q"));
});
test("resolves inherited protocol and nested helper data rather than guessing by names", () => {
  assert.equal(byId.get("kimi-coding-apikey").format,"claude");
  assert.equal(byId.get("xai-oauth").format,byId.get("xai").format);
  assert.equal(byId.get("cursor-api").format,"cursor");
  assert.deepEqual([byId.get("mlx-gemma").format,byId.get("mlx-gemma").declaredExecutor],["openai","default"]);
});
test("cloud agents, search, retirement guards and runnable chat names remain distinct", () => {
  assert.ok(summary.explicitlyBlockedCloudAgentChat.includes("jules"));
  assert.ok(!byId.has("jules") && !catalog.get("jules").services.includes("llm"));
  assert.ok(summary.searchGuardIds.includes("tavily-search"));
  assert.ok(summary.retiredRuntimeNames.includes("gemini-cli"));
  assert.ok(!summary.retiredRuntimeNames.includes("kiro"));
  assert.ok(summary.retiredRuntimeNames.includes("cgpt-web"));
  assert.ok(!summary.retiredRuntimeNames.includes("chatgpt-web"));
});
