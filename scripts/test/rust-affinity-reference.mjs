import assert from "node:assert/strict";
import { createHash } from "node:crypto";
import { readFileSync } from "node:fs";
import { registerHooks } from "node:module";
import { DatabaseSync } from "node:sqlite";

const db = new DatabaseSync(":memory:");
db.exec("CREATE TABLE key_value(namespace TEXT, key TEXT, value TEXT, PRIMARY KEY(namespace,key))");
export const getDbInstance = () => db;
export const touchConnectionLastUsed = () => {};
export const info = () => {};
function unexpected() {
  throw new Error("Unexpected dependency in the isolated Node reference");
}
export {
  unexpected as isModelExcludedByConnection,
  unexpected as isAccountQuotaExhausted,
  unexpected as isAccountUnavailable,
  unexpected as isModelLocked,
  unexpected as isComboPerModelTimeoutAbort,
};

const isolated = new Set([
  "./core",
  "@/lib/db/providers",
  "@/domain/connectionModelRules",
  "@/domain/quotaCache",
  "@omniroute/open-sse/services/accountFallback.ts",
  "@omniroute/open-sse/services/combo/comboAbortReasons.ts",
  "../utils/logger",
]);
registerHooks({
  resolve(specifier, context, next) {
    if (isolated.has(specifier)) return { url: import.meta.url, shortCircuit: true };
    if (specifier === "@/lib/db/sessionAccountAffinity") {
      return {
        url: new URL("../../src/lib/db/sessionAccountAffinity.ts", import.meta.url).href,
        shortCircuit: true,
      };
    }
    return next(specifier, context);
  },
});

async function compare() {
  const { extractSessionAffinityKey, selectSessionAffinityConnection } =
    await import("../../src/sse/services/sessionAffinityPin.ts");
  const { extractExternalSessionId, generateSessionId } =
    await import("../../open-sse/services/sessionManager.ts");
  const { cases, digest } = JSON.parse(readFileSync(0, "utf8"));
  const pool = [1, 2].map((priority) => ({ id: String(priority), priority }));
  for (const [index, { body, headers, selected }] of cases.entries()) {
    const input = new Headers(headers);
    const session =
      extractSessionAffinityKey(body, input) ||
      extractExternalSessionId(input) ||
      generateSessionId(body);
    const connection = await selectSessionAffinityConnection("codex", session, pool, 60000);
    assert.equal(Number(connection.id), selected, `routing mismatch at case ${index}`);
    await new Promise((resolve) => setTimeout(resolve, 2));
  }
  const rows = db.prepare("SELECT key FROM key_value ORDER BY key").all();
  const keys = rows.map(({ key }) => key).join("\n");
  assert.ok(createHash("sha256").update(keys).digest("hex") === digest, "pin keys differ");
  process.stdout.write(`Matched ${cases.length} turns and ${rows.length} distinct pins\n`);
}

compare().finally(() => db.close());
