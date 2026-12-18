/**
 * In-process checks of the original Node handlers at the fork baseline.
 * node --experimental-vm-modules --test rust-proxy/scripts/node-reference-contract.test.mjs
 *
 * Only the explicitly mapped, reviewed repository TS sources are evaluated.
 * Next/DB/auth IO is substituted; no Next boot, real socket, DB, credentials,
 * external fetch, or app env is involved. These are not benchmark timings.
 */
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { stripTypeScriptTypes } from "node:module";
import test from "node:test";
import { createContext, SourceTextModule, SyntheticModule } from "node:vm";

const ROOT = new URL("../../", import.meta.url);
const MODELS = "src/app/api/v1/models/";
const CATALOG = "src/app/api/v1/models/catalogRequest.ts";
const FAKE_BEARER = "fixture-approved-only";
const PUBLIC_CACHE_CONTROL = "no-store, no-cache, must-revalidate";

function loader(specs, globals = {}) {
  const context = createContext({
    Response, Request, Headers, URL, Buffer, ReadableStream, setImmediate,
    console: { error() {}, warn() {}, log() {} },
    process: {
      env: {}, version: "node-fixture", platform: "fixture", pid: 123,
      uptime: () => 4, memoryUsage: () => ({ rss: 8 }),
    },
    ...globals,
  });
  const modules = new Map();
  const loading = new Map();
  function lookup(name) {
    if (modules.has(name)) return modules.get(name);
    assert.ok(Object.hasOwn(specs, name), `No fixture for import ${name}`);
    const entry = specs[name];
    const opts = { context, identifier: typeof entry === "string" ? entry : name };
    let module;
    if (typeof entry === "string") {
      const source = readFileSync(new URL(entry, ROOT), "utf8");
      module = new SourceTextModule(stripTypeScriptTypes(source), {
        ...opts,
        importModuleDynamically: load,
      });
    } else {
      const exports = Object.keys(entry);
      module = new SyntheticModule(exports, function () {
        for (const key of exports) this.setExport(key, entry[key]);
      }, opts);
    }
    modules.set(name, module);
    return module;
  }
  async function load(name) {
    if (!loading.has(name)) {
      loading.set(name, (async () => {
        const m = lookup(name);
        if (m.status === "unlinked") await m.link(lookup);
        if (m.status === "linked") await m.evaluate();
        return m;
      })());
    }
    return loading.get(name);
  }
  return async (name) => (await load(name)).namespace;
}

const next = {
  NextResponse: { json: (payload, init) => Response.json(payload, init) },
  after: () => assert.fail("a real Next background task was not expected in this unit"),
};
const routed = (file, stubs = {}) => loader({ route: file, "next/server": next, ...stubs })("route");
const req = (path, options) => new Request(new URL(path, "http://fixture.invalid"), options);
const bearer = (path, token = FAKE_BEARER, method = "GET") =>
  req(path, { method, headers: { authorization: "Bearer " + token } });
const tokenFrom = (request) => request.headers.get("authorization")?.match(/^Bearer (.+)$/)?.[1] ?? null;

function assertTimestamp(value) {
  assert.equal(typeof value, "string");
  assert.match(value, /^\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}\.\d{3}Z$/);
  assert.ok(Number.isFinite(Date.parse(value)));
}

async function readProbe(response, timed) {
  assert.equal(response.status, 200);
  assert.match(response.headers.get("content-type") ?? "", /^application\/json\b/);
  assert.equal(response.headers.get("cache-control"), PUBLIC_CACHE_CONTROL);
  const { timestamp, ...rest } = await response.json();
  assertTimestamp(timestamp);
  if (timed) {
    assert.deepEqual(Object.keys(rest).sort(), ["latencyMs", "status"]);
    assert.ok(Number.isSafeInteger(rest.latencyMs) && rest.latencyMs >= 0);
    assert.equal(rest.status, "ok");
  } else {
    assert.deepEqual(rest, { status: "ok" });
  }
}

test("GET /api/health is liveness-only, public read probe, and non-cacheable", async () => {
  const { GET } = await routed("src/app/api/health/route.ts");
  await readProbe(await GET(), false);
  const { isPublicApiRoute } = await routed("src/shared/constants/publicApiRoutes.ts");
  assert.equal(isPublicApiRoute("/api/health", "GET"), true);
  assert.equal(isPublicApiRoute("/api/health", "HEAD"), true);
  assert.equal(isPublicApiRoute("/api/health", "POST"), false);
});

test("GET /api/health/ping success contains a nonnegative DB probe time", async () => {
  let calls = 0;
  const { GET } = await routed("src/app/api/health/ping/route.ts", {
    "@/lib/db/core": { pingDb: () => { calls++; return true; } },
  });
  await readProbe(await GET(), true);
  assert.equal(calls, 1);
});

for (const [label, pingDb, error] of [
  ["query failed", () => false, "db_query_failed"],
  ["probe raised", () => { throw new Error("internal synthetic failure"); }, "ping_failed"],
]) {
  test("GET /api/health/ping 503: " + label, async () => {
    const { GET } = await routed("src/app/api/health/ping/route.ts", { "@/lib/db/core": { pingDb } });
    const response = await GET();
    assert.equal(response.status, 503);
    assert.deepEqual(await response.json(), { status: "error", error });
  });
}

for (const [phase, status, body] of [
  ["ready", 200, "ok\n"], ["starting", 503, "starting\n"], ["stopping", 503, "stopping\n"],
]) {
  test(`probes in ${phase}: /healthz + /readyz share readiness, /livez remains liveness`, async () => {
    const load = loader({
      "/healthz": "src/app/healthz/route.ts",
      "/readyz": "src/app/readyz/route.ts",
      "/livez": "src/app/livez/route.ts",
      "../healthz/route": "src/app/healthz/route.ts",
      "@/lib/serverLifecycle": { getServerLifecyclePhase: () => phase },
      "@/lib/healthzLag": { observeHealthzEventLoopLag() {} },
    });
    for (const [path, expectedStatus, expectedBody] of [
      ["/healthz", status, body], ["/readyz", status, body], ["/livez", 200, "ok\n"],
    ]) {
      const handlers = await load(path);
      for (const method of ["GET", "HEAD"]) {
        const response = handlers[method]();
        assert.equal(response.status, expectedStatus);
        assert.equal(response.headers.get("cache-control"), "no-store");
        assert.match(response.headers.get("content-type") ?? "", /^text\/plain\b/);
        assert.equal(response.headers.get("content-length"), String(Buffer.byteLength(expectedBody)));
        assert.equal(await response.text(), method === "HEAD" ? "" : expectedBody);
      }
    }
  });
}

test("GET /api/monitoring/health reuses one snapshot but projects by management authorization", async () => {
  let builds = 0;
  const { GET } = await routed("src/app/api/monitoring/health/route.ts", {
    "@/lib/db/providers": { getProviderConnections: async () => [] },
    "@/lib/db/readCache": { getCachedSettings: async () => { builds++; return { setupComplete: true }; } },
    "@/lib/db/walMaintenance": { getWalMaintenanceState: () => null },
    "@/lib/monitoring/observability": "src/lib/monitoring/observability.ts",
    "@/lib/monitoring/buildSha": { readRunningBuildSha: () => "source-fixture" },
    "@/shared/constants/config": { APP_CONFIG: { version: "source-fixture-version" } },
    "@/shared/constants/providers": { AI_PROVIDERS: {} },
    "@/shared/utils/apiAuth": { isAuthenticated: async () => false },
    "@/lib/api/requireManagementAuth": { requireManagementAuth: async (r, options) => {
      assert.equal(options.alwaysRequireAuth, true);
      return tokenFrom(r) === FAKE_BEARER ? null : new Response(null, { status: 401 });
    } },
    "@omniroute/open-sse/services/codexAccount/index.ts": {
      createCodexAccountPool: () => assert.fail("no synthetic Codex connections were seeded"),
      getCodexParentAccountDiagnostic: () => assert.fail("no synthetic Codex connections were seeded"),
    },
    "@/shared/utils/circuitBreaker": { getAllCircuitBreakerStatuses: () => [] },
    "@omniroute/open-sse/services/rateLimitManager": {
      getAllRateLimitStatus: () => ({}), getLearnedLimits: () => ({}),
    },
    "@omniroute/open-sse/services/accountFallback": { getAllModelLockouts: () => [] },
    "@omniroute/open-sse/services/requestDedup.ts": { getInflightCount: () => 0 },
    "@omniroute/open-sse/services/quotaMonitor.ts": {
      getQuotaMonitorSummary: () => ({ active: 0 }), getQuotaMonitorSnapshots: () => [],
    },
    "@omniroute/open-sse/services/sessionManager.ts": {
      getActiveSessions: () => [], getAllActiveSessionCountsByKey: () => ({}),
    },
    "@/lib/credentialHealth/cache": { getCachedCredentialHealthSummary: () => undefined },
    "@/lib/localHealthCheck": { getAllHealthStatuses: () => ({}) },
    "@omniroute/open-sse/services/admission/runtime.ts": {
      getAdaptiveAdmissionRuntime: () => ({ snapshot: () => null }),
    },
    "@/shared/middleware/chatBodyAdmission": {
      perConnectionAdmissionController: { snapshot: () => null },
    },
  });
  const url = "/api/monitoring/health";
  // Seed the cache as a principal first, so the following public response proves the projection.
  const privileged = await GET(bearer(url));
  assert.equal(privileged.status, 200);
  const health = await privileged.json();
  assert.equal(health.status, "healthy");
  assert.equal(health.setupComplete, true);
  assert.equal(health.system.buildSha, "source-fixture");
  assert.equal(health.system.memoryUsage.rss, 8);
  for (const field of ["quotaMonitor", "providerHealth", "connectionHealth", "sessions", "walMaintenance"]) {
    assert.ok(Object.hasOwn(health, field), field);
  }
  const publicResponse = await GET(req(url));
  assert.equal(publicResponse.status, 200);
  assert.deepEqual(await publicResponse.json(), { status: "healthy", setupComplete: true });
  assert.equal(builds, 1);
});

for (const [label, token, secret, expected] of [
  ["signed out", undefined, "fixture-secret", false],
  ["no signing secret", "fixture-session", undefined, false],
  ["invalid session", "fixture-invalid", "fixture-secret", false],
  ["valid session", "fixture-session", "fixture-secret", true],
]) {
  test("GET /api/auth/status: " + label, async () => {
    const { GET } = await routed("src/app/api/auth/status/route.ts", {
      "next/headers": { cookies: async () => ({ get: (k) => {
        assert.equal(k, "fixture-cookie");
        return token === undefined ? undefined : { value: token };
      } }) },
      "@/shared/utils/dashboardSessionToken": {
        DASHBOARD_SESSION_COOKIE: "fixture-cookie",
        getDashboardJwtSecret: () => secret,
        verifyDashboardSessionToken: async (value, key) => {
          assert.equal(key, "fixture-secret");
          return value === "fixture-session" ? { sub: "fixture" } : null;
        },
      },
    });
    const response = await GET();
    assert.equal(response.status, 200);
    assert.deepEqual(await response.json(), { authenticated: expected });
  });
}

test("HEAD /v1/models is bodyless without building catalog; OPTIONS advertises read methods", async () => {
  const { HEAD, OPTIONS } = await routed(MODELS + "route.ts", {
    "./catalog": { getUnifiedModelsResponse: () => assert.fail("catalog should not build") },
  });
  const head = await HEAD();
  assert.equal(head.status, 200);
  assert.equal(head.headers.get("content-type"), "application/json");
  assert.equal(await head.text(), "");
  const options = await OPTIONS();
  assert.equal(options.status, 200);
  assert.equal(options.headers.get("access-control-allow-methods"), "GET, HEAD, OPTIONS");
});

test("the original client-API policy can deny a model HEAD before its probe handler", async () => {
  const { clientApiPolicy } = await routed("src/server/authz/policies/clientApi.ts", {
    "../context": "src/server/authz/context.ts",
    "@/shared/utils/apiAuth.ts": { isDashboardSessionAuthenticated: async () => false },
    "@/shared/utils/featureFlags": { isRequireApiKeyEnabled: () => true },
    "@/sse/services/auth.ts": { extractApiKey: tokenFrom },
    "@/sse/services/googApiKeyAuth.ts": { extractGoogApiKeyHeader: () => null },
    "../../../lib/db/apiKeys": { validateApiKey: async (token) => token === FAKE_BEARER },
  });
  const classify = await routed("src/server/authz/classify.ts", {
    "../../shared/constants/publicApiRoutes": "src/shared/constants/publicApiRoutes.ts",
  });
  const ctx = { classification: classify.classifyRoute("/v1/models", "HEAD"), requestId: "fixture" };
  assert.equal(ctx.classification.routeClass, "CLIENT_API");
  assert.equal(ctx.classification.normalizedPath, "/api/v1/models");
  const denied = await clientApiPolicy.evaluate({ ...ctx, request: req("/v1/models", { method: "HEAD" }) });
  assert.deepEqual(JSON.parse(JSON.stringify(denied)), {
    allow: false, status: 401, code: "AUTH_002", message: "Authentication required",
  });
  assert.equal((await clientApiPolicy.evaluate({
    ...ctx, request: bearer("/v1/models", FAKE_BEARER, "HEAD"),
  })).allow, true);
});

function catalogAuthStubs(options = {}) {
  return {
    "@/shared/utils/apiAuth": {
      hasConfiguredOidc: () => false,
      hasConfiguredPassword: () => false,
      isAuthRequired: async () => true,
      isDashboardSessionAuthenticated: async () => false,
      isLoopbackRequest: () => false,
      ...options,
    },
    "@/sse/services/auth": { extractApiKey: tokenFrom },
    "@/lib/db/apiKeys": {
      validateApiKey: async (value) => value === FAKE_BEARER, getApiKeysCount: async () => 0,
    },
  };
}

test("GET model handler auth returns stable, string-coded errors and accepts a validated key", async () => {
  const { getModelCatalogAuthRejection } = await routed(CATALOG, catalogAuthStubs());
  for (const [request, message] of [
    [req("/v1/models"), "Authentication required"],
    [bearer("/v1/models", "fixture-invalid"), "Invalid API key"],
  ]) {
    const answer = await getModelCatalogAuthRejection(request, {}, { "x-fixture": "kept" });
    assert.equal(answer.status, 401);
    assert.equal(answer.headers.get("x-fixture"), "kept");
    assert.deepEqual(await answer.json(), {
      error: { message, type: "invalid_api_key", code: "invalid_api_key" },
    });
  }
  assert.equal(await getModelCatalogAuthRejection(bearer("/v1/models"), {}, {}), null);
});

test("models key-count failure does not turn a configured authorization check into success", async () => {
  const stubs = catalogAuthStubs({ isLoopbackRequest: () => true });
  stubs["@/lib/db/apiKeys"].getApiKeysCount = () => { throw new Error("test DB unavailable"); };
  const { getModelCatalogAuthRejection } = await routed(CATALOG, stubs);
  const response = await getModelCatalogAuthRejection(req("/v1/models"), {}, {});
  assert.equal(response.status, 401);
});

test("original catalog page contract: explicit limit/cursor, unknown cursor, complete UTF-8 body", async () => {
  const { applyCatalogPage, catalogJsonResponse, parseCatalogPage } = await routed(MODELS + "catalogPagination.ts");
  const data = [{ id: "fixture-A" }, { id: "fixture-B" }, { id: "fixture-C" }];
  const page = (q) => JSON.parse(JSON.stringify(applyCatalogPage(data, parseCatalogPage(req("/v1/models?" + q)))));
  assert.deepEqual(page("limit=1&after=fixture-A"), { models: [data[1]], hasMore: true, lastId: "fixture-B" });
  assert.deepEqual(page("limit=1&after=not-present"), { models: [data[0]], hasMore: true, lastId: "fixture-A" });
  assert.deepEqual(page("limit=-1"), { models: data, hasMore: false, lastId: null });
  const payload = { object: "list", data: [{ id: "fixture-large", label: "測定".repeat(12000) }] };
  const packed = catalogJsonResponse(payload);
  const bytes = Buffer.from(await packed.arrayBuffer());
  assert.equal(packed.headers.get("content-length"), String(bytes.length));
  assert.deepEqual(JSON.parse(bytes.toString("utf8")), payload);
});

test("original formatter keeps the OpenAI envelope and adds cursor metadata only when paged", async () => {
  // This deliberately feeds preselected models to the formatter. It does not prove
  // catalog assembly from a DB, registry/allowlists, credential IO, or API middleware.
  const never = () => assert.fail("fixture expected serialization only");
  const entries = (...names) => Object.fromEntries(names.map((name) => [name, never]));
  const { finalizeCatalogResponse } = await routed(MODELS + "catalogResponse.ts", {
    ...catalogAuthStubs(),
    "./catalogRequest": CATALOG,
    "./catalogPagination": MODELS + "catalogPagination.ts",
    "./catalogOrder": MODELS + "catalogOrder.ts",
    "@/shared/constants/canonicalProviderOrder": {
      COMBO_GROUP: "combo", groupSortPriority: () => 0,
    },
    "./catalogHelpers": { maybeOmitCatalogModelName: (model) => model },
    "./catalogDedupe": entries("dedupeExactCatalogIds"),
    "./ccAliasPredicate": entries("buildCcAliasPredicate"),
    "./functionalGatewayPredicate": entries("buildFunctionalGatewayPredicate"),
    "@omniroute/open-sse/utils/noThinkingAlias": entries("appendNoThinkingVariants"),
    "@omniroute/open-sse/utils/claudeEffortVariants": entries("appendClaudeEffortVariants"),
    "@omniroute/open-sse/utils/syncedEffortVariants": entries("appendSyncedEffortVariants"),
    "@omniroute/open-sse/utils/ccDiscoveryAliases": entries("appendCcDiscoveryAliases"),
    "@omniroute/open-sse/utils/functionalGatewayMirrors": entries(
      "appendFunctionalGatewayMirrors", "isFunctionalGatewayMirror",
    ),
    "@/lib/db/ccDiscoveryAliases": entries("isCcAliasGlobalEnabled", "getCcAliasSettingsBulk"),
    "@/lib/db/functionalGatewayMirrors": entries(
      "isFunctionalGatewayGlobalEnabled", "getFunctionalGatewaySettingsBulk",
    ),
    "@omniroute/open-sse/config/providerRegistry": { getPassthroughProviders: never, REGISTRY: {} },
    "@/domain/connectionModelRules": entries("hasEligibleConnectionForModel"),
    "@/lib/modelMetadataRegistry": {
      disambiguateCatalogModelNames: (models) => models, enrichCatalogModelEntry: never,
    },
    "@/lib/modelCapabilityResolutionSnapshot": { createModelCapabilityResolutionSnapshot: () => ({}) },
    "@/shared/utils/featureFlags": {
      isModelCatalogNamesEnabled: () => false,
      ...entries("isNoThinkingAliasEnabled", "isDisableThinkingLevelVariantsEnabled"),
    },
  });
  const models = ["fixture-A", "fixture-B"].map((id) => ({ id, object: "model", owned_by: "combo" }));
  const run = (request, data = models) => finalizeCatalogResponse(request, data, never, {});
  const raw = await run(req("/v1/models"));
  assert.equal(raw.status, 200);
  const text = await raw.text();
  assert.equal(raw.headers.get("content-length"), String(Buffer.byteLength(text)));
  assert.deepEqual(JSON.parse(text), { object: "list", data: models });
  assert.deepEqual(await (await run(req("/v1/models?limit=1"))).json(), {
    object: "list", data: [models[0]], has_more: true, last_id: "fixture-A",
  });
  assert.deepEqual(await (await run(req("/v1/models"), [])).json(), { object: "list", data: [] });
});
