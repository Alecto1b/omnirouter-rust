import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import test from "node:test";
import { homeStatusResponse } from "../../src/app/api/settings/home/status.ts";
import { fetchHomeStatus } from "../../src/app/(dashboard)/home/fetchHomeStatus.ts";

const req = new Request("http://test.invalid/api/settings/home");

test("denied requests return the original response without reading state", async () => {
  const denial = new Response("denied", { status: 403 });
  const unreachable = () => { throw new Error("display state must not be read"); };
  assert.equal(await homeStatusResponse(req, {
    authorize: async (incoming) => { assert.equal(incoming, req); return denial; },
    readSettings: unreachable,
    isBootstrapped: unreachable,
  }), denial);
});

test("an authorization failure cannot become display defaults", async () => {
  await assert.rejects(homeStatusResponse(req, {
    authorize: async () => { throw new Error("auth unavailable"); },
    readSettings: () => { throw new Error("state called"); },
    isBootstrapped: () => { throw new Error("state called"); },
  }), /auth unavailable/);
});

test("authorized projection returns only two booleans and is never cached", async () => {
  for (const value of [true, false, undefined]) {
    const response = await homeStatusResponse(req, {
      authorize: async () => null,
      readSettings: async () => ({ setupComplete: value, unrelated: "must not leave server" }),
      isBootstrapped: () => true,
    });
    assert.equal(response.status, 200);
    assert.equal(response.headers.get("Cache-Control"), "private, no-store");
    assert.deepEqual(await response.json(), { setupComplete: Boolean(value), bootstrapped: true });
  }
});

test("browser reads same-origin settings without caching and accepts both flags", async () => {
  const signal = new AbortController().signal;
  const result = await fetchHomeStatus(signal, async (path, opts) => {
    assert.equal(path, "/api/settings/home");
    assert.equal(opts.signal, signal);
    assert.equal(opts.cache, "no-store");
    assert.equal(opts.credentials, "same-origin");
    return Response.json({ bootstrapped: false, setupComplete: true, ignored: "no client flag" });
  });
  assert.deepEqual(result, { bootstrapped: false, setupComplete: true });
});

test("denied, broken, malformed or cancelled response never implies first run", async () => {
  for (const reply of [
    () => new Response("unauthorized", { status: 401 }),
    () => new Response("down", { status: 503 }),
    () => new Response("<html>"),
    () => Response.json({}),
    () => Response.json({ setupComplete: false, bootstrapped: "false" }),
    () => Response.json(null),
    () => { throw new Error("offline"); },
  ]) {
    assert.equal(await fetchHomeStatus(new AbortController().signal, async () => reply()), null);
  }
  const controller = new AbortController();
  controller.abort();
  assert.equal(await fetchHomeStatus(controller.signal, async () => {
    throw new Error("Aborted");
  }), null);
});

test("aborting while reading JSON discards an otherwise valid response", async () => {
  const controller = new AbortController();
  const result = await fetchHomeStatus(controller.signal, async () => ({
    ok: true,
    json: async () => {
      controller.abort();
      return { setupComplete: false, bootstrapped: true };
    },
  }));
  assert.equal(result, null);
});

test("home page and its client status boundary have no direct server dependencies", () => {
  for (const file of ["page.tsx", "HomeStatusBanners.tsx", "fetchHomeStatus.ts"]) {
    const text = readFileSync(new URL("../../src/app/(dashboard)/home/" + file, import.meta.url), "utf8");
    assert.doesNotMatch(text, /force-dynamic|process\.env|loadHomeSettings|getMachineId|@\/lib\/db/);
  }
  const route = readFileSync(new URL("../../src/app/api/settings/home/route.ts", import.meta.url), "utf8");
  assert.match(route, /authorize:\s*requireManagementAuth/);
});
